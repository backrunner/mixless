//! Custom fused Metal SIMD and Metal 4 NAX (Neural Accelerator) kernels
//! executed through MLX's JIT kernel API.
//!
//! - Metal 3+ SIMD kernels (`simd.rs`) run on all Apple Silicon Macs (macOS 14+).
//! - Metal 4 NAX kernels (`nax.rs`) use Apple's `mpp::tensor_ops::matmul2d`
//!   hardware matrix engine when supported at runtime, with automatic fallback
//!   to MLX + Metal 3 SIMD on older GPUs/OSes.
mod int8;
mod nax;
mod simd;
#[cfg(test)]
mod tests;

pub(super) use int8::FastInt8;

use super::{failed, Api, Array, Device, Handle, EMPTY, FLOAT};
use crate::Result;
use std::{
    ffi::{c_char, CStr},
    rc::Rc,
};

pub(super) struct MetalKernel {
    api: &'static Api,
    handle: Handle,
}

impl Drop for MetalKernel {
    fn drop(&mut self) {
        if !self.handle.0.is_null() {
            // SAFETY: handle was allocated by mlx_fast_metal_kernel_new.
            unsafe { (self.api.fast_metal_kernel_free)(self.handle) };
        }
    }
}

pub(super) enum TemplateArg<'a> {
    Dtype(&'a CStr, i32),
    Int(&'a CStr, i32),
    Bool(&'a CStr, bool),
}

impl MetalKernel {
    pub(super) fn new(
        api: &'static Api,
        name: &CStr,
        inputs: &[&CStr],
        outputs: &[&CStr],
        source: &CStr,
        header: &CStr,
        ensure_row_contiguous: bool,
    ) -> Result<Self> {
        let in_ptrs: Vec<*const c_char> = inputs.iter().map(|s| s.as_ptr()).collect();
        let out_ptrs: Vec<*const c_char> = outputs.iter().map(|s| s.as_ptr()).collect();
        // SAFETY: MLX copies string contents before vector_string_new_data returns.
        let in_vec = unsafe { (api.vector_string_new_data)(in_ptrs.as_ptr(), in_ptrs.len()) };
        if in_vec.0.is_null() {
            return Err(failed());
        }
        let out_vec = unsafe { (api.vector_string_new_data)(out_ptrs.as_ptr(), out_ptrs.len()) };
        if out_vec.0.is_null() {
            unsafe { (api.vector_string_free)(in_vec) };
            return Err(failed());
        }
        let handle = unsafe {
            (api.fast_metal_kernel_new)(
                name.as_ptr(),
                in_vec,
                out_vec,
                source.as_ptr(),
                header.as_ptr(),
                ensure_row_contiguous,
                false,
            )
        };
        unsafe {
            (api.vector_string_free)(in_vec);
            (api.vector_string_free)(out_vec);
        }
        if handle.0.is_null() {
            return Err(failed());
        }
        Ok(Self { api, handle })
    }

    pub(super) fn apply(
        &self,
        ctx: &Rc<Device>,
        inputs: &[&Array],
        outputs: &[(&[i32], i32)],
        grid: [i32; 3],
        thread_group: [i32; 3],
        templates: &[TemplateArg<'_>],
    ) -> Result<Vec<Array>> {
        let in_ids: Vec<Handle> = inputs.iter().map(|a| a.id).collect();
        self.apply_handles(ctx, &in_ids, outputs, grid, thread_group, templates)
    }

    pub(super) fn apply_handles(
        &self,
        ctx: &Rc<Device>,
        in_ids: &[Handle],
        outputs: &[(&[i32], i32)],
        grid: [i32; 3],
        thread_group: [i32; 3],
        templates: &[TemplateArg<'_>],
    ) -> Result<Vec<Array>> {
        let api = self.api;
        let config = unsafe { (api.fast_metal_kernel_config_new)() };
        if config.0.is_null() {
            return Err(failed());
        }
        struct ConfigGuard<'a>(&'a Api, Handle);
        impl Drop for ConfigGuard<'_> {
            fn drop(&mut self) {
                unsafe { (self.0.fast_metal_kernel_config_free)(self.1) };
            }
        }
        let _guard = ConfigGuard(api, config);

        unsafe {
            if (api.fast_metal_kernel_config_set_grid)(config, grid[0], grid[1], grid[2]) != 0
                || (api.fast_metal_kernel_config_set_thread_group)(
                    config,
                    thread_group[0],
                    thread_group[1],
                    thread_group[2],
                ) != 0
            {
                return Err(failed());
            }
            for &(shape, dtype) in outputs {
                if (api.fast_metal_kernel_config_add_output_arg)(
                    config,
                    shape.as_ptr(),
                    shape.len(),
                    dtype,
                ) != 0
                {
                    return Err(failed());
                }
            }
            for arg in templates {
                let status = match *arg {
                    TemplateArg::Dtype(name, dt) => (api
                        .fast_metal_kernel_config_add_template_arg_dtype)(
                        config,
                        name.as_ptr(),
                        dt,
                    ),
                    TemplateArg::Int(name, val) => (api
                        .fast_metal_kernel_config_add_template_arg_int)(
                        config, name.as_ptr(), val
                    ),
                    TemplateArg::Bool(name, val) => (api
                        .fast_metal_kernel_config_add_template_arg_bool)(
                        config,
                        name.as_ptr(),
                        val,
                    ),
                };
                if status != 0 {
                    return Err(failed());
                }
            }
        }

        let in_vec = unsafe { (api.vector_array_new_data)(in_ids.as_ptr(), in_ids.len()) };
        if in_vec.0.is_null() {
            return Err(failed());
        }
        let mut out_vec = EMPTY;
        let status = unsafe {
            (api.fast_metal_kernel_apply)(&mut out_vec, self.handle, in_vec, config, ctx.stream)
        };
        unsafe { (api.vector_array_free)(in_vec) };
        if status != 0 || out_vec.0.is_null() {
            if !out_vec.0.is_null() {
                unsafe { (api.vector_array_free)(out_vec) };
            }
            return Err(failed());
        }

        struct VecGuard<'a>(&'a Api, Handle);
        impl Drop for VecGuard<'_> {
            fn drop(&mut self) {
                unsafe { (self.0.vector_array_free)(self.1) };
            }
        }
        let _out_guard = VecGuard(api, out_vec);

        let count = unsafe { (api.vector_array_size)(out_vec) };
        if count != outputs.len() {
            return Err(failed());
        }
        let mut results = Vec::with_capacity(count);
        for i in 0..count {
            let mut id = EMPTY;
            if unsafe { (api.vector_array_get)(&mut id, out_vec, i) } != 0 || id.0.is_null() {
                return Err(failed());
            }
            results.push(Array {
                id,
                ctx: ctx.clone(),
            });
        }
        Ok(results)
    }
}

pub(super) struct KernelSet {
    pub gelu4: MetalKernel,
    pub glu4: MetalKernel,
    pub group_norm: MetalKernel,
    pub layer_norm4: MetalKernel,
    pub gather_transpose_ln: MetalKernel,
    pub gather_transpose_ln_heads: MetalKernel,
    pub fusion_pair_ln: MetalKernel,
    pub qkv_rope_split: MetalKernel,
    pub q_rope: MetalKernel,
    pub kv_rope_split: MetalKernel,
    pub attn_out_transpose: MetalKernel,
    pub nax_linear: MetalKernel,
    pub nax_flash_attn: MetalKernel,
    pub nax_probe: MetalKernel,
}

impl KernelSet {
    pub(super) fn new(api: &'static Api) -> Result<Self> {
        Ok(Self {
            gelu4: MetalKernel::new(
                api,
                c"deformer_gelu4",
                &[c"x"],
                &[c"out"],
                simd::GELU4_SRC,
                simd::ERF_HEADER,
                true,
            )?,
            glu4: MetalKernel::new(
                api,
                c"deformer_glu4",
                &[c"x"],
                &[c"out"],
                simd::GLU4_SRC,
                c"",
                true,
            )?,
            group_norm: MetalKernel::new(
                api,
                c"deformer_group_norm",
                &[c"x", c"weight", c"bias"],
                &[c"out"],
                simd::GROUP_NORM_SRC,
                c"",
                true,
            )?,
            layer_norm4: MetalKernel::new(
                api,
                c"deformer_layer_norm4",
                &[c"x", c"weight", c"bias"],
                &[c"out"],
                simd::LAYER_NORM4_SRC,
                c"",
                true,
            )?,
            gather_transpose_ln: MetalKernel::new(
                api,
                c"deformer_gather_transpose_ln",
                &[c"src", c"weight", c"bias", c"start_buf"],
                &[c"x_out", c"norm_out"],
                simd::GATHER_TRANSPOSE_LN_SRC,
                c"",
                true,
            )?,
            gather_transpose_ln_heads: MetalKernel::new(
                api,
                c"deformer_gather_transpose_ln_heads",
                &[c"src", c"weight", c"bias", c"start_buf"],
                &[c"x_kept", c"norm_kept", c"norm_full"],
                simd::GATHER_TRANSPOSE_LN_HEADS_SRC,
                c"",
                true,
            )?,
            fusion_pair_ln: MetalKernel::new(
                api,
                c"deformer_fusion_pair_ln",
                &[c"x", c"skip", c"weight", c"bias", c"start_buf"],
                &[c"x_out", c"norm_out"],
                simd::FUSION_PAIR_LN_SRC,
                c"",
                true,
            )?,
            qkv_rope_split: MetalKernel::new(
                api,
                c"deformer_qkv_rope_split",
                &[c"qkv", c"q_scale", c"k_scale", c"cos_tab", c"sin_tab"],
                &[c"q_out", c"k_out", c"v_out"],
                simd::QKV_ROPE_SPLIT_SRC,
                c"",
                true,
            )?,
            q_rope: MetalKernel::new(
                api,
                c"deformer_q_rope",
                &[c"q_in", c"q_scale", c"cos_tab", c"sin_tab"],
                &[c"q_out"],
                simd::Q_ROPE_SRC,
                c"",
                true,
            )?,
            kv_rope_split: MetalKernel::new(
                api,
                c"deformer_kv_rope_split",
                &[c"kv_in", c"k_scale", c"cos_tab", c"sin_tab"],
                &[c"k_out", c"v_out"],
                simd::KV_ROPE_SPLIT_SRC,
                c"",
                true,
            )?,
            attn_out_transpose: MetalKernel::new(
                api,
                c"deformer_attn_out_transpose",
                &[c"x"],
                &[c"out"],
                simd::ATTN_OUT_TRANSPOSE_SRC,
                c"",
                true,
            )?,
            nax_linear: MetalKernel::new(
                api,
                c"deformer_nax_linear",
                &[c"a", c"w", c"bias", c"res"],
                &[c"out"],
                nax::NAX_LINEAR_SRC,
                nax::MPP_HEADER,
                true,
            )?,
            nax_flash_attn: MetalKernel::new(
                api,
                c"deformer_nax_flash_attn",
                &[c"q", c"k", c"v"],
                &[c"out"],
                nax::NAX_FLASH_ATTN_SRC,
                nax::MPP_HEADER,
                true,
            )?,
            nax_probe: MetalKernel::new(
                api,
                c"deformer_nax_probe",
                &[c"x"],
                &[c"out"],
                nax::NAX_PROBE_SRC,
                nax::MPP_HEADER,
                true,
            )?,
        })
    }

    pub(super) fn probe_nax(&self, dev: &Rc<Device>) -> bool {
        if std::env::var("MIXLESS_DEFORMER_NO_NAX").as_deref() == Ok("1") {
            return false;
        }
        let ones = vec![1.0f32; 16 * 16];
        let Ok(dummy) = Array::new(dev, &ones, &[16, 16]) else {
            return false;
        };
        let Ok(outs) = self.nax_probe.apply(
            dev,
            &[&dummy],
            &[(&[16, 16], FLOAT)],
            [32, 1, 1],
            [32, 1, 1],
            &[],
        ) else {
            return false;
        };
        outs[0]
            .read()
            .is_ok_and(|v| v.first().copied().is_some_and(|x| (x - 16.0).abs() < 1e-3))
    }
}
