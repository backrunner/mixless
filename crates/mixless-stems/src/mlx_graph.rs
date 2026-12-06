//! Apple Silicon MLX graph rewrites for the pinned BS-RoFormer separator.
//!
//! Transformations (zero model-weight tampering; exact FP32 by default, verified
//! `< 7e-5` raw spectral max_abs and `< 4e-7` waveform max_abs vs CPU FP32):
//! 1. Batch all 4 stems x 62 bands of `mask_estimators.{0..3}` (2,122 nodes,
//!    496 separate MatMuls) into 1 batched Layer-0 GEMM + 7 contiguous width-grouped
//!    Layer-1 batched GEMMs (~65 nodes total).
//! 2. Batch all 62 `band_split` RMSNorm + MatMul branches (808 nodes) into 7
//!    contiguous width-grouped batched `SimplifiedLayerNormalization` + `MatMul`
//!    + `Add` groups.
//! 3. Fuse all remaining Transformer `ReduceL2 -> ... -> Mul(weight)` chains into
//!    `SimplifiedLayerNormalization` so MLX EP dispatches `mlx_fast_rms_norm`.
//! 4. Optional `MIXLESS_MLX_GRAPH_FP16=1`: run the 16-layer Transformer body in
//!    FP16 while keeping `band_split`, RoPE angle/trig (`Range -> Einsum ->
//!    Cos/Sin`), `mask_estimators`, and the final complex mask multiply in FP32
//!    (`waveform max_abs < 2.5e-4`, ~1.5x faster GPU).
use crate::{check, Error, Result};
use onnx_protobuf::{
    attribute_proto::AttributeType, tensor_proto::DataType, AttributeProto, GraphProto, Message,
    ModelProto, NodeProto, TensorProto,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

pub(super) const CACHE_VERSION: &str = "bs-roformer-mlx-opt-v9";

const DT_FLOAT: i32 = DataType::FLOAT as i32;
const DT_FLOAT16: i32 = DataType::FLOAT16 as i32;

pub(super) enum PreparedModel {
    File(PathBuf),
    Memory(Vec<u8>),
}

/// Return a cached or freshly rewritten ONNX graph for `MLXExecutionProvider`.
/// Disk caching is optional and best-effort so read-only bundles/DMGs still work.
pub(super) fn prepare_separator(
    path: &Path,
    cache_root: Option<&Path>,
    active: &impl Fn() -> bool,
) -> Result<PreparedModel> {
    check(active)?;
    let fp16_transformer = std::env::var("MIXLESS_MLX_GRAPH_FP16").as_deref() == Ok("1");
    let variant = if fp16_transformer {
        format!("{CACHE_VERSION}-fp16")
    } else {
        format!("{CACHE_VERSION}-fp32")
    };
    if let Some(root) = cache_root {
        let dir = root.join("mlx").join(&variant);
        let cached = dir.join(format!("{}.onnx", crate::models::SEPARATOR_HASH));
        if cached.is_file() {
            return Ok(PreparedModel::File(cached));
        }
        if std::fs::create_dir_all(&dir).is_ok() {
            if let Ok(_lock) = crate::lock::acquire(&dir.join(".rewrite.lock"), active) {
                if cached.is_file() {
                    return Ok(PreparedModel::File(cached));
                }
                let bytes = rewrite_file(path, fp16_transformer, active)?;
                let tmp = dir.join(format!(".tmp-{}-{}.onnx", std::process::id(), variant));
                if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &cached).is_ok() {
                    return Ok(PreparedModel::File(cached));
                }
                let _ = std::fs::remove_file(&tmp);
                return Ok(PreparedModel::Memory(bytes));
            }
        }
    }
    Ok(PreparedModel::Memory(rewrite_file(
        path,
        fp16_transformer,
        active,
    )?))
}

fn rewrite_file(
    path: &Path,
    fp16_transformer: bool,
    active: &impl Fn() -> bool,
) -> Result<Vec<u8>> {
    check(active)?;
    let bytes = std::fs::read(path)?;
    check(active)?;
    let mut model = ModelProto::parse_from_bytes(&bytes)
        .map_err(|e| Error::Model(format!("Read MLX source graph: {e}")))?;
    let stats = optimize_model(&mut model, fp16_transformer)?;
    tracing::info!(
        fused_rmsnorm = stats.fused_rmsnorm,
        batched_mask_estimators = stats.batched_mask_estimators,
        batched_band_split = stats.batched_band_split,
        fp16_transformer,
        removed_casts = stats.removed_casts,
        "Prepared optimized MLX BS-RoFormer graph"
    );
    check(active)?;
    model
        .write_to_bytes()
        .map_err(|e| Error::Model(format!("Serialize MLX optimized graph: {e}")))
}

#[derive(Default, Debug)]
struct Stats {
    fused_rmsnorm: usize,
    batched_mask_estimators: bool,
    batched_band_split: bool,
    removed_casts: usize,
}

fn optimize_model(model: &mut ModelProto, fp16_transformer: bool) -> Result<Stats> {
    let mut stats = Stats::default();
    let graph = model
        .graph
        .as_mut()
        .ok_or_else(|| Error::Model("ONNX model missing graph".into()))?;

    stats.batched_mask_estimators = batch_mask_estimators(graph);
    stats.batched_band_split = batch_band_split(graph);
    stats.fused_rmsnorm = fuse_rmsnorms(graph);

    if fp16_transformer && stats.batched_band_split && stats.batched_mask_estimators {
        stats.removed_casts = convert_transformer_to_fp16(graph);
    }

    prune_unused_initializers(graph);
    Ok(stats)
}

/// Replace all 4 stems x 62 bands of `mask_estimators.{0..3}` + `/Unsqueeze_{2..5}`
/// + `/Concat_17` with 1 batched Layer-0 GEMM + 7 contiguous width-grouped Layer-1
/// batched GEMMs. Weights remain FP16 initializers with a single Cast to FP32 so
/// cached graphs stay compact and FP32 precision is exact.
fn batch_mask_estimators(graph: &mut GraphProto) -> bool {
    let cast_src: HashMap<String, String> = graph
        .node
        .iter()
        .filter(|n| n.op_type == "Cast" && n.input.len() == 1 && n.output.len() == 1)
        .map(|n| (n.output[0].clone(), n.input[0].clone()))
        .collect();
    let inits: HashMap<String, usize> = graph
        .initializer
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name.clone(), i))
        .collect();
    let node_by_name: HashMap<String, usize> = graph
        .node
        .iter()
        .enumerate()
        .map(|(i, n)| (n.name.clone(), i))
        .collect();

    // Verify expected boundary nodes exist.
    let Some(&concat17_idx) = node_by_name.get("/Concat_17") else {
        return false;
    };
    let Some(&split0_idx) = node_by_name.get("/mask_estimators.0/Split") else {
        return false;
    };
    let input_tensor = graph.node[split0_idx].input[0].clone();
    let output_tensor = graph.node[concat17_idx].output[0].clone();

    // Collect Layer-0 and Layer-1 weight/bias initializer indices for all 4 stems x 62 bands.
    let mut w0_idx = [[0usize; 62]; 4];
    let mut b0_idx = [[0usize; 62]; 4];
    let mut w1_idx = [[0usize; 62]; 4];
    let mut b1_idx = [[0usize; 62]; 4];
    let mut widths = [0i64; 62];
    let mut old_casts: HashSet<String> = HashSet::new();

    for s in 0..4 {
        for b in 0..62 {
            let mm0_name =
                format!("/mask_estimators.{s}/to_freqs.{b}/to_freqs.{b}.0/to_freqs.{b}.0.0/MatMul");
            let add0_name =
                format!("/mask_estimators.{s}/to_freqs.{b}/to_freqs.{b}.0/to_freqs.{b}.0.0/Add");
            let mm1_name =
                format!("/mask_estimators.{s}/to_freqs.{b}/to_freqs.{b}.0/to_freqs.{b}.0.2/MatMul");
            let add1_name =
                format!("/mask_estimators.{s}/to_freqs.{b}/to_freqs.{b}.0/to_freqs.{b}.0.2/Add");
            let (Some(&i_mm0), Some(&i_add0), Some(&i_mm1), Some(&i_add1)) = (
                node_by_name.get(&mm0_name),
                node_by_name.get(&add0_name),
                node_by_name.get(&mm1_name),
                node_by_name.get(&add1_name),
            ) else {
                return false;
            };
            let w0_ref = &graph.node[i_mm0].input[1];
            let w0_init_name = cast_src.get(w0_ref).unwrap_or(w0_ref);
            if cast_src.contains_key(w0_ref) {
                old_casts.insert(w0_ref.clone());
            }
            let w1_ref = &graph.node[i_mm1].input[1];
            let w1_init_name = cast_src.get(w1_ref).unwrap_or(w1_ref);
            if cast_src.contains_key(w1_ref) {
                old_casts.insert(w1_ref.clone());
            }
            let Some(b0_ref) = graph.node[i_add0]
                .input
                .iter()
                .find(|x| inits.contains_key(*x))
            else {
                return false;
            };
            let Some(b1_ref) = graph.node[i_add1]
                .input
                .iter()
                .find(|x| inits.contains_key(*x))
            else {
                return false;
            };
            let (Some(&iw0), Some(&ib0), Some(&iw1), Some(&ib1)) = (
                inits.get(w0_init_name),
                inits.get(b0_ref),
                inits.get(w1_init_name),
                inits.get(b1_ref),
            ) else {
                return false;
            };
            let tw0 = &graph.initializer[iw0];
            let tw1 = &graph.initializer[iw1];
            if tw0.dims != [384, 768] || tw0.data_type != DT_FLOAT16 || tw1.data_type != DT_FLOAT16
            {
                return false;
            }
            if tw1.dims.len() != 2 || tw1.dims[0] != 768 || tw1.dims[1] % 2 != 0 {
                return false;
            }
            if s == 0 {
                widths[b] = tw1.dims[1];
            } else if widths[b] != tw1.dims[1] {
                return false;
            }
            w0_idx[s][b] = iw0;
            b0_idx[s][b] = ib0;
            w1_idx[s][b] = iw1;
            b1_idx[s][b] = ib1;
        }
    }

    // Build contiguous width runs over bands 0..62.
    let mut runs: Vec<(usize, usize, i64)> = Vec::new();
    for (b, &w) in widths.iter().enumerate() {
        if let Some(last) = runs.last_mut().filter(|r| r.2 == w) {
            last.1 += 1;
        } else {
            runs.push((b, 1, w));
        }
    }

    // Stack Layer-0 weights `[62, 384, 3072]` (FP16) and biases `[62, 1, 3072]` (FP32).
    let mut w0_raw = Vec::with_capacity(62 * 384 * 3072 * 2);
    for b in 0..62 {
        let slices: [&[u8]; 4] =
            std::array::from_fn(|s| graph.initializer[w0_idx[s][b]].raw_data.as_slice());
        if slices.iter().any(|sl| sl.len() != 384 * 768 * 2) {
            return false;
        }
        for row in 0..384 {
            let off = row * 768 * 2;
            for sl in slices {
                w0_raw.extend_from_slice(&sl[off..off + 768 * 2]);
            }
        }
    }
    let mut b0_floats = Vec::with_capacity(62 * 3072);
    for b in 0..62 {
        for s in 0..4 {
            let Some(vals) = tensor_as_f32(&graph.initializer[b0_idx[s][b]]) else {
                return false;
            };
            if vals.len() != 768 {
                return false;
            }
            b0_floats.extend_from_slice(&vals);
        }
    }

    let mut new_inits: Vec<TensorProto> = Vec::new();
    let mut new_nodes: Vec<NodeProto> = Vec::new();

    // Shapes / constants
    let sh_x3d = "__mlx_me_x3d".to_string();
    let sh_h0_4d = "__mlx_me_h0_4d".to_string();
    let sh_split_runs = "__mlx_me_split_runs".to_string();
    let sh_out_4d = "__mlx_me_out_4d".to_string();
    new_inits.push(tensor_i64(&sh_x3d, &[62, 801, 384]));
    new_inits.push(tensor_i64(&sh_h0_4d, &[62, 801, 4, 768]));
    new_inits.push(tensor_i64(
        &sh_split_runs,
        &runs.iter().map(|r| r.1 as i64).collect::<Vec<_>>(),
    ));
    let total_bins: i64 = runs.iter().map(|&(_, g, w)| g as i64 * (w / 2)).sum();
    new_inits.push(tensor_i64(&sh_out_4d, &[1, 4, 801, total_bins]));

    // X: [1, 801, 62, 384] -> Transpose([0, 2, 1, 3]) -> Reshape([62, 801, 384])
    new_nodes.push(node_transpose(
        "__mlx_me_x_tr",
        &input_tensor,
        "__mlx_me_x_tr_out",
        &[0, 2, 1, 3],
    ));
    new_nodes.push(node_reshape(
        "__mlx_me_x_rs",
        "__mlx_me_x_tr_out",
        &sh_x3d,
        "__mlx_me_x_3d",
    ));
    // W0 + Cast(fp16->fp32) + B0
    let w0_fp16 = "__mlx_me_w0_fp16".to_string();
    let w0_fp32 = "__mlx_me_w0_fp32".to_string();
    let b0_name = "__mlx_me_b0".to_string();
    new_inits.push(tensor_raw(&w0_fp16, DT_FLOAT16, &[62, 384, 3072], w0_raw));
    new_inits.push(tensor_f32(&b0_name, &[62, 1, 3072], &b0_floats));
    new_nodes.push(node_cast("__mlx_me_w0_cast", &w0_fp16, &w0_fp32, DT_FLOAT));
    // Layer 0 batched GEMM + bias + Tanh
    new_nodes.push(node_bin(
        "__mlx_me_mm0",
        "MatMul",
        "__mlx_me_x_3d",
        &w0_fp32,
        "__mlx_me_mm0_out",
    ));
    new_nodes.push(node_bin(
        "__mlx_me_add0",
        "Add",
        "__mlx_me_mm0_out",
        &b0_name,
        "__mlx_me_add0_out",
    ));
    new_nodes.push(node_unary(
        "__mlx_me_tanh0",
        "Tanh",
        "__mlx_me_add0_out",
        "__mlx_me_h0_flat",
    ));
    // [62, 801, 3072] -> Reshape([62, 801, 4, 768]) -> Transpose([2, 0, 1, 3]) -> [4, 62, 801, 768]
    new_nodes.push(node_reshape(
        "__mlx_me_h0_rs",
        "__mlx_me_h0_flat",
        &sh_h0_4d,
        "__mlx_me_h0_4d_out",
    ));
    new_nodes.push(node_transpose(
        "__mlx_me_h0_tr",
        "__mlx_me_h0_4d_out",
        "__mlx_me_h0_stems",
        &[2, 0, 1, 3],
    ));

    // Split along axis 1 into the 7 contiguous band width groups.
    let split_outs: Vec<String> = (0..runs.len())
        .map(|g| format!("__mlx_me_grp_{g}"))
        .collect();
    let mut sp = NodeProto::new();
    sp.name = "__mlx_me_split_runs_op".into();
    sp.op_type = "Split".into();
    sp.input = vec!["__mlx_me_h0_stems".into(), sh_split_runs];
    sp.output = split_outs.clone();
    sp.attribute.push(attr_int("axis", 1));
    new_nodes.push(sp);

    let mut group_concat_inputs = Vec::with_capacity(runs.len());
    for (g, &(start, count, w)) in runs.iter().enumerate() {
        let mut w1_raw = Vec::with_capacity(4 * count * 768 * w as usize * 2);
        let mut b1_floats = Vec::with_capacity(4 * count * w as usize);
        for s in 0..4 {
            for b in start..start + count {
                let sl = &graph.initializer[w1_idx[s][b]].raw_data;
                if sl.len() != 768 * w as usize * 2 {
                    return false;
                }
                w1_raw.extend_from_slice(sl);
                let Some(bv) = tensor_as_f32(&graph.initializer[b1_idx[s][b]]) else {
                    return false;
                };
                if bv.len() != w as usize {
                    return false;
                }
                b1_floats.extend_from_slice(&bv);
            }
        }
        let w1_fp16 = format!("__mlx_me_w1_{g}_fp16");
        let w1_fp32 = format!("__mlx_me_w1_{g}_fp32");
        let b1_name = format!("__mlx_me_b1_{g}");
        let sp_glu_name = format!("__mlx_me_glu_sp_{g}");
        let out_rs_shape = format!("__mlx_me_out_rs_{g}");
        new_inits.push(tensor_raw(
            &w1_fp16,
            DT_FLOAT16,
            &[4, count as i64, 768, w],
            w1_raw,
        ));
        new_inits.push(tensor_f32(&b1_name, &[4, count as i64, 1, w], &b1_floats));
        new_inits.push(tensor_i64(&sp_glu_name, &[w / 2, w / 2]));
        new_inits.push(tensor_i64(&out_rs_shape, &[4, 801, count as i64 * (w / 2)]));

        new_nodes.push(node_cast(
            &format!("__mlx_me_w1_{g}_cast"),
            &w1_fp16,
            &w1_fp32,
            DT_FLOAT,
        ));
        let mm_out = format!("__mlx_me_mm1_{g}");
        let add_out = format!("__mlx_me_add1_{g}");
        let val_out = format!("__mlx_me_val_{g}");
        let gate_out = format!("__mlx_me_gate_{g}");
        let sig_out = format!("__mlx_me_sig_{g}");
        let glu_out = format!("__mlx_me_glu_{g}");
        let tr_out = format!("__mlx_me_tr1_{g}");
        let flat_out = format!("__mlx_me_flat_{g}");
        new_nodes.push(node_bin(
            &format!("__mlx_me_mm1_{g}_op"),
            "MatMul",
            &split_outs[g],
            &w1_fp32,
            &mm_out,
        ));
        new_nodes.push(node_bin(
            &format!("__mlx_me_add1_{g}_op"),
            "Add",
            &mm_out,
            &b1_name,
            &add_out,
        ));
        let mut glu_sp = NodeProto::new();
        glu_sp.name = format!("__mlx_me_glu_sp_{g}_op");
        glu_sp.op_type = "Split".into();
        glu_sp.input = vec![add_out, sp_glu_name];
        glu_sp.output = vec![val_out.clone(), gate_out.clone()];
        glu_sp.attribute.push(attr_int("axis", -1));
        new_nodes.push(glu_sp);
        new_nodes.push(node_unary(
            &format!("__mlx_me_sig_{g}_op"),
            "Sigmoid",
            &gate_out,
            &sig_out,
        ));
        new_nodes.push(node_bin(
            &format!("__mlx_me_mul_{g}_op"),
            "Mul",
            &val_out,
            &sig_out,
            &glu_out,
        ));
        new_nodes.push(node_transpose(
            &format!("__mlx_me_tr1_{g}_op"),
            &glu_out,
            &tr_out,
            &[0, 2, 1, 3],
        ));
        new_nodes.push(node_reshape(
            &format!("__mlx_me_rs1_{g}_op"),
            &tr_out,
            &out_rs_shape,
            &flat_out,
        ));
        group_concat_inputs.push(flat_out);
    }

    let mut cat = NodeProto::new();
    cat.name = "__mlx_me_concat_groups".into();
    cat.op_type = "Concat".into();
    cat.input = group_concat_inputs;
    cat.output = vec!["__mlx_me_all_stems".into()];
    cat.attribute.push(attr_int("axis", -1));
    new_nodes.push(cat);
    new_nodes.push(node_reshape(
        "__mlx_me_final_rs",
        "__mlx_me_all_stems",
        &sh_out_4d,
        &output_tensor,
    ));

    // Splice into graph, removing all old mask_estimators.* nodes, `/Unsqueeze_{2..5}`,
    // `/Constant_{102..105}`, `/Concat_17`, and the 496 dead weight Cast nodes.
    let drop_names: HashSet<&str> = [
        "/Constant_102",
        "/Unsqueeze_2",
        "/Constant_103",
        "/Unsqueeze_3",
        "/Constant_104",
        "/Unsqueeze_4",
        "/Constant_105",
        "/Unsqueeze_5",
        "/Concat_17",
    ]
    .into_iter()
    .collect();
    let old_nodes = std::mem::take(&mut graph.node);
    let mut out_nodes = Vec::with_capacity(old_nodes.len());
    let mut inserted = false;
    for node in old_nodes {
        let is_old_cast =
            node.op_type == "Cast" && node.output.first().is_some_and(|o| old_casts.contains(o));
        let is_old_mask =
            node.name.starts_with("/mask_estimators.") || drop_names.contains(node.name.as_str());
        if is_old_cast {
            continue;
        }
        if is_old_mask {
            if !inserted && node.name == "/Concat_17" {
                out_nodes.extend(std::mem::take(&mut new_nodes));
                inserted = true;
            }
            continue;
        }
        out_nodes.push(node);
    }
    if !inserted {
        return false;
    }
    graph.node = out_nodes;
    graph.initializer.extend(new_inits);
    true
}

/// Replace all 62 `band_split` RMSNorm + MatMul + Add branches (808 nodes) with
/// 7 contiguous width-grouped batched `SimplifiedLayerNormalization` + `MatMul` + `Add`.
fn batch_band_split(graph: &mut GraphProto) -> bool {
    let cast_src: HashMap<String, String> = graph
        .node
        .iter()
        .filter(|n| n.op_type == "Cast" && n.input.len() == 1 && n.output.len() == 1)
        .map(|n| (n.output[0].clone(), n.input[0].clone()))
        .collect();
    let inits: HashMap<String, usize> = graph
        .initializer
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name.clone(), i))
        .collect();
    let node_by_name: HashMap<String, usize> = graph
        .node
        .iter()
        .enumerate()
        .map(|(i, n)| (n.name.clone(), i))
        .collect();

    let (Some(&split_idx), Some(&concat_idx)) = (
        node_by_name.get("/band_split/Split"),
        node_by_name.get("/band_split/Concat"),
    ) else {
        return false;
    };
    let input_tensor = graph.node[split_idx].input[0].clone();
    let output_tensor = graph.node[concat_idx].output[0].clone();

    let mut gamma_idx = [0usize; 62];
    let mut w_idx = [0usize; 62];
    let mut b_idx = [0usize; 62];
    let mut dims = [0i64; 62];
    let mut old_casts: HashSet<String> = HashSet::new();

    for b in 0..62 {
        let mul1_name = format!("/band_split/to_features.{b}/to_features.{b}.0/Mul_1");
        let mm_name = format!("/band_split/to_features.{b}/to_features.{b}.1/MatMul");
        let add_name = format!("/band_split/to_features.{b}/to_features.{b}.1/Add");
        let (Some(&i_mul1), Some(&i_mm), Some(&i_add)) = (
            node_by_name.get(&mul1_name),
            node_by_name.get(&mm_name),
            node_by_name.get(&add_name),
        ) else {
            return false;
        };
        let Some(g_ref) = graph.node[i_mul1]
            .input
            .iter()
            .find(|x| inits.contains_key(*x))
        else {
            return false;
        };
        let w_ref = &graph.node[i_mm].input[1];
        let w_init_name = cast_src.get(w_ref).unwrap_or(w_ref);
        if cast_src.contains_key(w_ref) {
            old_casts.insert(w_ref.clone());
        }
        let Some(b_ref) = graph.node[i_add]
            .input
            .iter()
            .find(|x| inits.contains_key(*x))
        else {
            return false;
        };
        let (Some(&ig), Some(&iw), Some(&ib)) =
            (inits.get(g_ref), inits.get(w_init_name), inits.get(b_ref))
        else {
            return false;
        };
        let tw = &graph.initializer[iw];
        if tw.dims.len() != 2 || tw.dims[1] != 384 || tw.data_type != DT_FLOAT16 {
            return false;
        }
        dims[b] = tw.dims[0];
        gamma_idx[b] = ig;
        w_idx[b] = iw;
        b_idx[b] = ib;
    }

    let mut runs: Vec<(usize, usize, i64)> = Vec::new();
    for (b, &d) in dims.iter().enumerate() {
        if let Some(last) = runs.last_mut().filter(|r| r.2 == d) {
            last.1 += 1;
        } else {
            runs.push((b, 1, d));
        }
    }

    let mut new_inits: Vec<TensorProto> = Vec::new();
    let mut new_nodes: Vec<NodeProto> = Vec::new();

    let sp_sizes = "__mlx_bs_split_sizes".to_string();
    new_inits.push(tensor_i64(
        &sp_sizes,
        &runs
            .iter()
            .map(|&(_, g, d)| g as i64 * d)
            .collect::<Vec<_>>(),
    ));
    let split_outs: Vec<String> = (0..runs.len())
        .map(|g| format!("__mlx_bs_grp_{g}"))
        .collect();
    let mut sp = NodeProto::new();
    sp.name = "__mlx_bs_split_op".into();
    sp.op_type = "Split".into();
    sp.input = vec![input_tensor, sp_sizes];
    sp.output = split_outs.clone();
    sp.attribute.push(attr_int("axis", -1));
    new_nodes.push(sp);

    let mut cat_inputs = Vec::with_capacity(runs.len());
    for (g, &(start, count, d)) in runs.iter().enumerate() {
        let mut g_floats = Vec::with_capacity(count * d as usize);
        let mut w_raw = Vec::with_capacity(count * d as usize * 384 * 2);
        let mut b_floats = Vec::with_capacity(count * 384);
        for b in start..start + count {
            let Some(gv) = tensor_as_f32(&graph.initializer[gamma_idx[b]]) else {
                return false;
            };
            if gv.len() != d as usize {
                return false;
            }
            g_floats.extend_from_slice(&gv);
            let sl = &graph.initializer[w_idx[b]].raw_data;
            if sl.len() != d as usize * 384 * 2 {
                return false;
            }
            w_raw.extend_from_slice(sl);
            let Some(bv) = tensor_as_f32(&graph.initializer[b_idx[b]]) else {
                return false;
            };
            if bv.len() != 384 {
                return false;
            }
            b_floats.extend_from_slice(&bv);
        }
        let sh_name = format!("__mlx_bs_sh_{g}");
        let ones_name = format!("__mlx_bs_ones_{g}");
        let gamma_name = format!("__mlx_bs_gamma_{g}");
        let w_fp16 = format!("__mlx_bs_w_{g}_fp16");
        let w_fp32 = format!("__mlx_bs_w_{g}_fp32");
        let b_name = format!("__mlx_bs_b_{g}");

        new_inits.push(tensor_i64(&sh_name, &[801, count as i64, d]));
        new_inits.push(tensor_f32(&ones_name, &[d], &vec![1f32; d as usize]));
        new_inits.push(tensor_f32(&gamma_name, &[count as i64, 1, d], &g_floats));
        new_inits.push(tensor_raw(
            &w_fp16,
            DT_FLOAT16,
            &[count as i64, d, 384],
            w_raw,
        ));
        new_inits.push(tensor_f32(&b_name, &[count as i64, 1, 384], &b_floats));
        new_nodes.push(node_cast(
            &format!("__mlx_bs_w_{g}_cast"),
            &w_fp16,
            &w_fp32,
            DT_FLOAT,
        ));

        let rs_out = format!("__mlx_bs_rs_{g}");
        let tr_out = format!("__mlx_bs_tr_{g}");
        let rms_out = format!("__mlx_bs_rms_{g}");
        let norm_out = format!("__mlx_bs_norm_{g}");
        let mm_out = format!("__mlx_bs_mm_{g}");
        let add_out = format!("__mlx_bs_add_{g}");
        new_nodes.push(node_reshape(
            &format!("__mlx_bs_rs_{g}_op"),
            &split_outs[g],
            &sh_name,
            &rs_out,
        ));
        new_nodes.push(node_transpose(
            &format!("__mlx_bs_tr_{g}_op"),
            &rs_out,
            &tr_out,
            &[1, 0, 2],
        ));
        let mut rms = NodeProto::new();
        rms.name = format!("__mlx_bs_rms_{g}_op");
        rms.op_type = "SimplifiedLayerNormalization".into();
        rms.input = vec![tr_out, ones_name];
        rms.output = vec![rms_out.clone()];
        rms.attribute.push(attr_int("axis", -1));
        rms.attribute.push(attr_float("epsilon", 1e-24 / d as f32));
        new_nodes.push(rms);
        new_nodes.push(node_bin(
            &format!("__mlx_bs_gmul_{g}_op"),
            "Mul",
            &rms_out,
            &gamma_name,
            &norm_out,
        ));
        new_nodes.push(node_bin(
            &format!("__mlx_bs_mm_{g}_op"),
            "MatMul",
            &norm_out,
            &w_fp32,
            &mm_out,
        ));
        new_nodes.push(node_bin(
            &format!("__mlx_bs_add_{g}_op"),
            "Add",
            &mm_out,
            &b_name,
            &add_out,
        ));
        cat_inputs.push(add_out);
    }

    let sh_final = "__mlx_bs_final_4d".to_string();
    new_inits.push(tensor_i64(&sh_final, &[1, 801, 62, 384]));
    let mut cat = NodeProto::new();
    cat.name = "__mlx_bs_concat_op".into();
    cat.op_type = "Concat".into();
    cat.input = cat_inputs;
    cat.output = vec!["__mlx_bs_cat_out".into()];
    cat.attribute.push(attr_int("axis", 0));
    new_nodes.push(cat);
    new_nodes.push(node_transpose(
        "__mlx_bs_final_tr",
        "__mlx_bs_cat_out",
        "__mlx_bs_tr_out",
        &[1, 0, 2],
    ));
    new_nodes.push(node_reshape(
        "__mlx_bs_final_rs",
        "__mlx_bs_tr_out",
        &sh_final,
        &output_tensor,
    ));

    let old_nodes = std::mem::take(&mut graph.node);
    let mut out_nodes = Vec::with_capacity(old_nodes.len());
    let mut inserted = false;
    for node in old_nodes {
        let is_old_cast =
            node.op_type == "Cast" && node.output.first().is_some_and(|o| old_casts.contains(o));
        if is_old_cast {
            continue;
        }
        if node.name.starts_with("/band_split/")
            || node.output.first().map(String::as_str) == Some("onnx::Split_1381")
        {
            if !inserted && node.name == "/band_split/Concat" {
                out_nodes.extend(std::mem::take(&mut new_nodes));
                inserted = true;
            }
            continue;
        }
        out_nodes.push(node);
    }
    if !inserted {
        return false;
    }
    graph.node = out_nodes;
    graph.initializer.extend(new_inits);
    true
}

fn fuse_rmsnorms(graph: &mut GraphProto) -> usize {
    let mut const_scalars: HashMap<String, f32> = HashMap::new();
    for node in &graph.node {
        if node.op_type == "Constant" && node.output.len() == 1 {
            if let Some(val) = constant_scalar_f32(node) {
                const_scalars.insert(node.output[0].clone(), val);
            }
        }
    }
    let init_names: HashSet<String> = graph.initializer.iter().map(|t| t.name.clone()).collect();
    let mut consumers: HashMap<String, usize> = HashMap::new();
    for node in &graph.node {
        for input in &node.input {
            if !input.is_empty() {
                *consumers.entry(input.clone()).or_insert(0) += 1;
            }
        }
    }
    let old_nodes = std::mem::take(&mut graph.node);
    let mut replace_at: HashMap<usize, NodeProto> = HashMap::new();
    let mut skip = vec![false; old_nodes.len()];
    let mut count = 0usize;

    for i in 0..old_nodes.len() {
        if old_nodes[i].op_type != "ReduceL2" || i + 8 >= old_nodes.len() {
            continue;
        }
        if skip[i..=i + 8].iter().any(|&s| s) {
            continue;
        }
        let seq_ok = old_nodes[i + 1].op_type == "Constant"
            && old_nodes[i + 2].op_type == "Clip"
            && old_nodes[i + 3].op_type == "Shape"
            && old_nodes[i + 4].op_type == "Expand"
            && old_nodes[i + 5].op_type == "Div"
            && old_nodes[i + 6].op_type == "Constant"
            && old_nodes[i + 7].op_type == "Mul"
            && old_nodes[i + 8].op_type == "Mul";
        if !seq_ok {
            continue;
        }
        let x = &old_nodes[i].input[0];
        let rl2_out = &old_nodes[i].output[0];
        let clip = &old_nodes[i + 2];
        let shape = &old_nodes[i + 3];
        let expand = &old_nodes[i + 4];
        let div = &old_nodes[i + 5];
        let mul_sqrt = &old_nodes[i + 7];
        let mul_w = &old_nodes[i + 8];
        if shape.input.first() != Some(x)
            || clip.input.first() != Some(rl2_out)
            || expand.input.first() != clip.output.first()
            || expand.input.get(1) != shape.output.first()
            || div.input.first() != Some(x)
            || div.input.get(1) != expand.output.first()
            || mul_sqrt.input.first() != div.output.first()
        {
            continue;
        }
        let Some(&eps) = clip.input.get(1).and_then(|n| const_scalars.get(n)) else {
            continue;
        };
        let Some(&sqrt_d) = mul_sqrt.input.get(1).and_then(|n| const_scalars.get(n)) else {
            continue;
        };
        let mul_sqrt_out = &mul_sqrt.output[0];
        if consumers.get(mul_sqrt_out).copied() != Some(1) {
            continue;
        }
        let weight = if mul_w.input.first() == Some(mul_sqrt_out) {
            mul_w.input.get(1)
        } else if mul_w.input.get(1) == Some(mul_sqrt_out) {
            mul_w.input.first()
        } else {
            None
        };
        let Some(weight) = weight else {
            continue;
        };
        if !init_names.contains(weight) {
            continue;
        }
        let dim = (sqrt_d * sqrt_d).round();
        if !(dim >= 1. && (dim.sqrt() - sqrt_d).abs() < 1e-4) {
            continue;
        }
        let eps_rms = (eps * eps / dim).max(1e-30);
        for flag in &mut skip[i..=i + 8] {
            *flag = true;
        }
        let mut rms = NodeProto::new();
        rms.name = format!("{}/fused_rmsnorm", old_nodes[i].name);
        rms.op_type = "SimplifiedLayerNormalization".into();
        rms.input = vec![x.clone(), weight.clone()];
        rms.output = mul_w.output.clone();
        rms.attribute.push(attr_int("axis", -1));
        rms.attribute.push(attr_float("epsilon", eps_rms));
        replace_at.insert(i + 8, rms);
        count += 1;
    }

    let mut rebuilt = Vec::with_capacity(old_nodes.len());
    for (i, node) in old_nodes.into_iter().enumerate() {
        if let Some(r) = replace_at.remove(&i) {
            rebuilt.push(r);
        } else if !skip[i] {
            rebuilt.push(node);
        }
    }
    graph.node = rebuilt;
    count
}

/// Run the 16-layer Transformer body in FP16 while keeping `band_split`, RoPE
/// angle/trig tables (`Range -> Einsum -> Cos/Sin`), `mask_estimators`, and the
/// final complex mask multiply in FP32.
fn convert_transformer_to_fp16(graph: &mut GraphProto) -> usize {
    if !graph.node.iter().any(|n| n.name == "__mlx_bs_final_rs")
        || !graph.node.iter().any(|n| n.name == "__mlx_me_x_tr")
    {
        return 0;
    }

    let mut fp32_nodes: HashSet<String> = HashSet::new();
    let mut in_tail = false;
    for node in &graph.node {
        if node.name == "/Unsqueeze_6" {
            in_tail = true;
        }
        if in_tail
            || node.name.starts_with("__mlx_bs_")
            || node.name.starts_with("__mlx_me_")
            || node.name == "/Transpose_18"
        {
            fp32_nodes.insert(node.name.clone());
        }
    }

    // Keep RoPE angle/trig generation (`Range -> Einsum -> ... -> Cos/Sin`) in
    // FP32 so large time indices (up to 800) do not lose phase precision in FP16.
    // Only the final `cos`/`sin` outputs (in [-1, 1]) are cast to FP16.
    let mut producer: HashMap<&str, usize> = HashMap::new();
    for (idx, node) in graph.node.iter().enumerate() {
        for out_name in &node.output {
            if !out_name.is_empty() {
                producer.insert(out_name.as_str(), idx);
            }
        }
    }
    let mut rope_trig_nodes: HashSet<String> = HashSet::new();
    let mut rope_stack: Vec<usize> = Vec::new();
    for (idx, node) in graph.node.iter().enumerate() {
        if node.op_type == "Cos" || node.op_type == "Sin" {
            rope_trig_nodes.insert(node.name.clone());
            rope_stack.push(idx);
        }
    }
    let mut rope_visited: HashSet<usize> = HashSet::new();
    while let Some(idx) = rope_stack.pop() {
        if !rope_visited.insert(idx) {
            continue;
        }
        let node = &graph.node[idx];
        fp32_nodes.insert(node.name.clone());
        if node.op_type == "Shape" {
            continue;
        }
        for inp in &node.input {
            if let Some(&p) = producer.get(inp.as_str()) {
                rope_stack.push(p);
            }
        }
    }

    let mut used_outside: HashSet<String> = HashSet::new();
    let mut used_inside: HashSet<String> = HashSet::new();
    for node in &graph.node {
        let inside = !fp32_nodes.contains(&node.name);
        for input in &node.input {
            if !input.is_empty() {
                if inside {
                    used_inside.insert(input.clone());
                } else {
                    used_outside.insert(input.clone());
                }
            }
        }
    }

    let mut init_types: HashMap<String, i32> = HashMap::new();
    for tensor in &mut graph.initializer {
        if tensor.data_type == DT_FLOAT
            && used_inside.contains(&tensor.name)
            && !used_outside.contains(&tensor.name)
        {
            convert_tensor_f32_to_f16(tensor);
        }
        init_types.insert(tensor.name.clone(), tensor.data_type);
    }
    for node in &mut graph.node {
        if fp32_nodes.contains(&node.name) {
            continue;
        }
        if node.op_type == "Constant" || node.op_type == "ConstantOfShape" {
            for attr in &mut node.attribute {
                if attr.name == "value" {
                    if let Some(tensor) = attr.t.as_mut() {
                        if tensor.data_type == DT_FLOAT {
                            convert_tensor_f32_to_f16(tensor);
                        }
                    }
                }
            }
        }
    }

    let old_nodes = std::mem::take(&mut graph.node);
    let mut rename: HashMap<String, String> = HashMap::new();
    let mut out = Vec::with_capacity(old_nodes.len() + 32);
    let mut removed_casts = 0usize;

    for mut node in old_nodes {
        if node.name == "__mlx_bs_final_rs" {
            let orig_out = node.output[0].clone();
            let pre = format!("{orig_out}__mlx_fp32");
            node.output[0] = pre.clone();
            out.push(node);
            out.push(node_cast(
                "/transformer/input_to_fp16",
                &pre,
                &orig_out,
                DT_FLOAT16,
            ));
            continue;
        }
        if node.name == "__mlx_me_x_tr" {
            let src = node.input[0].clone();
            let mapped = rename.get(&src).cloned().unwrap_or(src);
            let fp32_in = format!("{mapped}__mlx_fp32");
            out.push(node_cast(
                "/mask_estimators/input_to_fp32",
                &mapped,
                &fp32_in,
                DT_FLOAT,
            ));
            node.input[0] = fp32_in;
            out.push(node);
            continue;
        }
        if rope_trig_nodes.contains(&node.name) {
            let orig_out = node.output[0].clone();
            let f32_out = format!("{orig_out}__mlx_rope_f32");
            node.output[0] = f32_out.clone();
            out.push(node);
            out.push(node_cast(
                &format!("{orig_out}__to_fp16"),
                &f32_out,
                &orig_out,
                DT_FLOAT16,
            ));
            continue;
        }
        if fp32_nodes.contains(&node.name) {
            out.push(node);
            continue;
        }
        for input in &mut node.input {
            if let Some(mapped) = rename.get(input) {
                *input = mapped.clone();
            }
        }
        if node.op_type == "Cast" && attr_int_val(&node, "to") == Some(DT_FLOAT as i64) {
            let src = &node.input[0];
            if init_types.get(src).copied() == Some(DT_FLOAT16) {
                rename.insert(node.output[0].clone(), src.clone());
                removed_casts += 1;
                continue;
            }
            for attr in &mut node.attribute {
                if attr.name == "to" {
                    attr.i = DT_FLOAT16 as i64;
                }
            }
        }
        out.push(node);
    }
    graph.node = out;
    graph.value_info.clear();
    removed_casts
}

fn prune_unused_initializers(graph: &mut GraphProto) {
    let mut used: HashSet<String> = HashSet::new();
    for node in &graph.node {
        for input in &node.input {
            if !input.is_empty() {
                used.insert(input.clone());
            }
        }
    }
    graph.initializer.retain(|t| used.contains(&t.name));
}

fn node_cast(name: &str, input: &str, output: &str, to: i32) -> NodeProto {
    let mut n = NodeProto::new();
    n.name = name.into();
    n.op_type = "Cast".into();
    n.input = vec![input.into()];
    n.output = vec![output.into()];
    n.attribute.push(attr_int("to", to as i64));
    n
}

fn node_transpose(name: &str, input: &str, output: &str, perm: &[i64]) -> NodeProto {
    let mut n = NodeProto::new();
    n.name = name.into();
    n.op_type = "Transpose".into();
    n.input = vec![input.into()];
    n.output = vec![output.into()];
    n.attribute.push(attr_ints("perm", perm));
    n
}

fn node_reshape(name: &str, input: &str, shape: &str, output: &str) -> NodeProto {
    let mut n = NodeProto::new();
    n.name = name.into();
    n.op_type = "Reshape".into();
    n.input = vec![input.into(), shape.into()];
    n.output = vec![output.into()];
    n
}

fn node_bin(name: &str, op: &str, a: &str, b: &str, output: &str) -> NodeProto {
    let mut n = NodeProto::new();
    n.name = name.into();
    n.op_type = op.into();
    n.input = vec![a.into(), b.into()];
    n.output = vec![output.into()];
    n
}

fn node_unary(name: &str, op: &str, a: &str, output: &str) -> NodeProto {
    let mut n = NodeProto::new();
    n.name = name.into();
    n.op_type = op.into();
    n.input = vec![a.into()];
    n.output = vec![output.into()];
    n
}

fn attr_float(name: &str, value: f32) -> AttributeProto {
    let mut attr = AttributeProto::new();
    attr.name = name.into();
    attr.type_ = AttributeType::FLOAT.into();
    attr.f = value;
    attr
}

fn attr_int(name: &str, value: i64) -> AttributeProto {
    let mut attr = AttributeProto::new();
    attr.name = name.into();
    attr.type_ = AttributeType::INT.into();
    attr.i = value;
    attr
}

fn attr_ints(name: &str, values: &[i64]) -> AttributeProto {
    let mut attr = AttributeProto::new();
    attr.name = name.into();
    attr.type_ = AttributeType::INTS.into();
    attr.ints = values.to_vec();
    attr
}

fn attr_int_val(node: &NodeProto, name: &str) -> Option<i64> {
    node.attribute.iter().find(|a| a.name == name).map(|a| a.i)
}

fn tensor_i64(name: &str, values: &[i64]) -> TensorProto {
    let mut t = TensorProto::new();
    t.name = name.into();
    t.data_type = DataType::INT64 as i32;
    t.dims = vec![values.len() as i64];
    t.int64_data = values.to_vec();
    t
}

fn tensor_f32(name: &str, dims: &[i64], values: &[f32]) -> TensorProto {
    let mut t = TensorProto::new();
    t.name = name.into();
    t.data_type = DT_FLOAT;
    t.dims = dims.to_vec();
    let mut raw = Vec::with_capacity(values.len() * 4);
    for &v in values {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    t.raw_data = raw;
    t
}

fn tensor_raw(name: &str, data_type: i32, dims: &[i64], raw: Vec<u8>) -> TensorProto {
    let mut t = TensorProto::new();
    t.name = name.into();
    t.data_type = data_type;
    t.dims = dims.to_vec();
    t.raw_data = raw;
    t
}

fn tensor_as_f32(tensor: &TensorProto) -> Option<Vec<f32>> {
    if tensor.data_type != DT_FLOAT {
        return None;
    }
    if !tensor.float_data.is_empty() {
        return Some(tensor.float_data.clone());
    }
    if tensor.raw_data.len() % 4 == 0 {
        return Some(
            tensor
                .raw_data
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        );
    }
    None
}

fn constant_scalar_f32(node: &NodeProto) -> Option<f32> {
    let attr = node.attribute.iter().find(|a| a.name == "value")?;
    let tensor = attr.t.as_ref()?;
    if tensor.data_type != DT_FLOAT {
        return None;
    }
    if tensor.float_data.len() == 1 {
        return Some(tensor.float_data[0]);
    }
    if tensor.raw_data.len() == 4 {
        return Some(f32::from_le_bytes(tensor.raw_data[..4].try_into().ok()?));
    }
    None
}

fn convert_tensor_f32_to_f16(tensor: &mut TensorProto) {
    let floats: Vec<f32> = if !tensor.float_data.is_empty() {
        std::mem::take(&mut tensor.float_data)
    } else if !tensor.raw_data.is_empty() {
        tensor
            .raw_data
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    } else {
        return;
    };
    let mut raw = Vec::with_capacity(floats.len() * 2);
    for v in floats {
        raw.extend_from_slice(&f32_to_f16_bits(v).to_le_bytes());
    }
    tensor.data_type = DT_FLOAT16;
    tensor.raw_data = raw;
}

/// IEEE-754 binary32 -> binary16 (round-to-nearest-even, finite clamping).
#[inline]
fn f32_to_f16_bits(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;
    if exp == 255 {
        return if frac != 0 {
            sign | 0x7e00
        } else {
            sign | 0x7c00
        };
    }
    let new_exp = exp - 127 + 15;
    if new_exp >= 31 {
        return sign | 0x7bff;
    }
    if new_exp <= 0 {
        if new_exp < -10 {
            return sign;
        }
        let mant = (frac | 0x0080_0000) >> (1 - new_exp);
        let round_bit = 1u32 << 12;
        let sticky = mant & (round_bit - 1);
        let rounded = if (mant & round_bit) != 0 && (sticky != 0 || ((mant >> 13) & 1) != 0) {
            (mant >> 13) + 1
        } else {
            mant >> 13
        };
        return sign | (rounded as u16);
    }
    let round_bit = 1u32 << 12;
    let sticky = frac & (round_bit - 1);
    let mut half_frac = frac >> 13;
    let mut half_exp = new_exp as u32;
    if (frac & round_bit) != 0 && (sticky != 0 || (half_frac & 1) != 0) {
        half_frac += 1;
        if half_frac == 0x400 {
            half_frac = 0;
            half_exp += 1;
            if half_exp >= 31 {
                return sign | 0x7bff;
            }
        }
    }
    sign | ((half_exp as u16) << 10) | (half_frac as u16)
}
