//! Safe, thread-affine tensor operations over the pinned Apple MLX C ABI.
//! The runtime lives in Frameworks. Nothing is linked into the app's minimum
//! deployment target, and no handle crosses an inference worker boundary.
mod footprint;
mod kernels;
mod ops;
use super::graph::Tensor;
use crate::{Error, Result};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{c_char, c_void, CStr},
    ptr,
    rc::Rc,
    sync::OnceLock,
};

#[repr(transparent)]
#[derive(Clone, Copy)]
struct Handle(*mut c_void);

type Out = *mut Handle;
type Ints = *const i32;
type Callback = unsafe extern "C" fn(*const c_char, *mut c_void);
type Destructor = unsafe extern "C" fn(*mut c_void);
const EMPTY: Handle = Handle(ptr::null_mut());
const HALF: i32 = 9;
const FLOAT: i32 = 10;

thread_local! {static LAST_ERROR: RefCell<Option<String>>=const{RefCell::new(None)};}

// The default MLX handler exits the process, even on recoverable driver errors.
unsafe extern "C" fn on_error(message: *const c_char, _: *mut c_void) {
    if !message.is_null() {
        // SAFETY: mlx-c supplies a NUL-terminated diagnostic until this callback returns.
        let text = unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned();
        let _ = LAST_ERROR.try_with(|last| {
            if let Ok(mut slot) = last.try_borrow_mut() {
                *slot = Some(text)
            }
        });
    }
}

fn failed() -> Error {
    Error::Accelerator(
        LAST_ERROR
            .with(|e| e.take())
            .unwrap_or_else(|| "tensor operation failed".into()),
    )
}

macro_rules! api {
    ($($name:ident ($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        struct Api { $($name:unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+ }
        impl Api {
            fn load()->std::result::Result<Self,String> {
                let lib=crate::runtime::mlx().map_err(|e|e.to_string())?;
                // SAFETY: signatures match the libmlxc shipped by the specific,
                // checksum-pinned MLX EP wheel. runtime::mlx keeps it loaded.
                let api=unsafe { Self { $($name:*lib.get(concat!("mlx_",stringify!($name),"\0").as_bytes()).map_err(|e|e.to_string())?,)+ } };
                unsafe{ (api.set_error_handler)(on_error,ptr::null_mut(),None) };
                Ok(api)
            }
        }
    };
}
api! {
    set_error_handler(Callback,*mut c_void,Option<Destructor>);
    set_cache_limit(*mut usize,usize)->i32;
    clear_cache()->i32;
    default_gpu_stream_new()->Handle;
    stream_free(Handle)->i32;
    synchronize(Handle)->i32;
    array_new_data(*const c_void,Ints,i32,i32)->Handle;
    array_free(Handle)->i32;
    array_data_float32(Handle)->*const f32;
    array_dtype(Handle)->i32;
    array_size(Handle)->usize;
    array_ndim(Handle)->usize;
    array_shape(Handle)->Ints;
    array_eval(Handle)->i32;
    vector_array_new_data(*const Handle,usize)->Handle;
    vector_array_get(Out,Handle,usize)->i32;
    vector_array_size(Handle)->usize;
    vector_array_free(Handle)->i32;
    vector_string_new_data(*const *const c_char,usize)->Handle;
    vector_string_free(Handle)->i32;
    async_eval(Handle)->i32;
    contiguous(Out,Handle,bool,Handle)->i32;
    astype(Out,Handle,i32,Handle)->i32;
    broadcast_to(Out,Handle,Ints,usize,Handle)->i32;
    add(Out,Handle,Handle,Handle)->i32;
    multiply(Out,Handle,Handle,Handle)->i32;
    sigmoid(Out,Handle,Handle)->i32;
    addmm(Out,Handle,Handle,Handle,f32,f32,Handle)->i32;
    reshape(Out,Handle,Ints,usize,Handle)->i32;
    transpose_axes(Out,Handle,Ints,usize,Handle)->i32;
    slice(Out,Handle,Ints,usize,Ints,usize,Ints,usize,Handle)->i32;
    pad(Out,Handle,Ints,usize,Ints,usize,Ints,usize,Handle,*const c_char,Handle)->i32;
    concatenate_axis(Out,Handle,i32,Handle)->i32;
    conv1d(Out,Handle,Handle,i32,i32,i32,i32,Handle)->i32;
    conv2d(Out,Handle,Handle,i32,i32,i32,i32,i32,i32,i32,Handle)->i32;
    conv_transpose2d(Out,Handle,Handle,i32,i32,i32,i32,i32,i32,i32,i32,i32,Handle)->i32;
    fast_layer_norm(Out,Handle,Handle,Handle,f32,Handle)->i32;
    // mlx-c 0.32 as shipped has force_fused, no window_size.
    fast_scaled_dot_product_attention(Out,Handle,Handle,Handle,f32,*const c_char,Handle,Handle,bool,Handle)->i32;
    fast_metal_kernel_new(*const c_char,Handle,Handle,*const c_char,*const c_char,bool,bool)->Handle;
    fast_metal_kernel_free(Handle)->i32;
    fast_metal_kernel_config_new()->Handle;
    fast_metal_kernel_config_free(Handle)->i32;
    fast_metal_kernel_config_add_output_arg(Handle,Ints,usize,i32)->i32;
    fast_metal_kernel_config_set_grid(Handle,i32,i32,i32)->i32;
    fast_metal_kernel_config_set_thread_group(Handle,i32,i32,i32)->i32;
    fast_metal_kernel_config_add_template_arg_dtype(Handle,*const c_char,i32)->i32;
    fast_metal_kernel_config_add_template_arg_int(Handle,*const c_char,i32)->i32;
    fast_metal_kernel_config_add_template_arg_bool(Handle,*const c_char,bool)->i32;
    fast_metal_kernel_apply(*mut Handle,Handle,Handle,Handle,Handle)->i32;
}

pub(in super::super) struct Device {
    api: &'static Api,
    stream: Handle,
    kernels: kernels::KernelSet,
    fast_int8: RefCell<Option<kernels::FastInt8>>,
    start_bufs: RefCell<HashMap<i32, Handle>>,
    use_nax: Cell<bool>,
    previous_cache_limit: Option<usize>,
    dtype: i32,
}
impl Device {
    fn start_buf(&self, start: i32) -> Result<Handle> {
        if let Some(&h) = self.start_bufs.borrow().get(&start) {
            return Ok(h);
        }
        let val = [start as f32];
        let dims = [1i32];
        let id = unsafe { (self.api.array_new_data)(val.as_ptr().cast(), dims.as_ptr(), 1, FLOAT) };
        if id.0.is_null() {
            return Err(failed());
        }
        if unsafe { (self.api.array_eval)(id) } != 0 {
            unsafe { (self.api.array_free)(id) };
            return Err(failed());
        }
        self.start_bufs.borrow_mut().insert(start, id);
        Ok(id)
    }

    pub(in super::super) fn full_precision(&self) -> bool {
        self.dtype == FLOAT
    }

    pub(in super::super) fn fast_int8_active(&self) -> bool {
        self.fast_int8.borrow().is_some()
    }

    pub(in super::super) fn open(precision: super::MlxPrecision, small: bool) -> Result<Rc<Self>> {
        static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
        let api = API
            .get_or_init(Api::load)
            .as_ref()
            .map_err(|e| Error::Model(e.clone()))?;
        // SAFETY: MLX owns the returned stream until the paired stream_free.
        let stream = unsafe { (api.default_gpu_stream_new)() };
        if stream.0.is_null() {
            return Err(failed());
        }
        let kernel_set = kernels::KernelSet::new(api)?;
        let mut device = Self {
            api,
            stream,
            kernels: kernel_set,
            fast_int8: RefCell::new(None),
            start_bufs: RefCell::new(HashMap::new()),
            use_nax: Cell::new(false),
            previous_cache_limit: None,
            dtype: match precision {
                super::MlxPrecision::Half | super::MlxPrecision::FastInt8 => HALF,
                super::MlxPrecision::Float => FLOAT,
            },
        };
        let mut previous = 0;
        if unsafe { (api.set_cache_limit)(&mut previous, 512 << 20) } != 0 {
            return Err(failed());
        }
        device.previous_cache_limit = Some(previous);
        let rc = Rc::new(device);
        let nax = rc.kernels.probe_nax(&rc);
        rc.use_nax.set(nax);
        if nax && precision == super::MlxPrecision::FastInt8 {
            *rc.fast_int8.borrow_mut() = Some(kernels::FastInt8::new(api)?);
        }
        // Size the MLX buffer pool per model so DeFormer-M's 569 MiB bottleneck
        // tensor is reused without thrashing macOS VM allocation, while keeping
        // both models well inside footprint.rs's physical memory guard.
        let cache_mib: usize = if small {
            512
        } else if nax {
            768
        } else {
            640
        };
        if cache_mib != 512 {
            let mut ignored = 0;
            if unsafe { (api.set_cache_limit)(&mut ignored, cache_mib << 20) } != 0 {
                return Err(failed());
            }
        }
        tracing::info!(
            nax,
            small,
            cache_mib,
            fast_int8 = rc.fast_int8_active(),
            full_precision = rc.full_precision(),
            "Initialized DeFormer MLX Metal device"
        );
        Ok(rc)
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: Last local owner. Drain cancelled tile work before freeing.
        unsafe {
            (self.api.synchronize)(self.stream);
        }
        if let Some(int8) = self.fast_int8.get_mut().take() {
            int8.clear();
        }
        for (_, h) in self.start_bufs.get_mut().drain() {
            if !h.0.is_null() {
                unsafe { (self.api.array_free)(h) };
            }
        }
        unsafe {
            (self.api.stream_free)(self.stream);
            (self.api.clear_cache)();
            if let Some(limit) = self.previous_cache_limit {
                let mut previous = 0;
                (self.api.set_cache_limit)(&mut previous, limit);
            }
        }
    }
}

pub(in super::super) struct Array {
    id: Handle,
    ctx: Rc<Device>,
}

impl Drop for Array {
    fn drop(&mut self) {
        // SAFETY: Each successful constructor transfers exactly one array handle.
        unsafe { (self.ctx.api.array_free)(self.id) };
    }
}

impl Array {
    fn new(ctx: &Rc<Device>, values: &[f32], dims: &[i32]) -> Result<Self> {
        let count = dims
            .iter()
            .try_fold(1usize, |a, &d| a.checked_mul(usize::try_from(d).ok()?));
        if count != Some(values.len()) || dims.len() > 8 {
            return Err(Error::Model("Invalid input tensor".into()));
        }
        // SAFETY: MLX copies count f32 elements and dims before returning.
        let id = unsafe {
            (ctx.api.array_new_data)(
                values.as_ptr().cast(),
                dims.as_ptr(),
                dims.len() as i32,
                FLOAT,
            )
        };
        if id.0.is_null() {
            return Err(failed());
        }
        Ok(Self {
            id,
            ctx: ctx.clone(),
        })
    }
    fn op(&self, call: impl FnOnce(&Api, Out, Handle) -> i32) -> Result<Self> {
        let mut result = Self {
            id: EMPTY,
            ctx: self.ctx.clone(),
        };
        if call(self.ctx.api, &mut result.id, self.ctx.stream) != 0 || result.id.0.is_null() {
            return Err(failed());
        }
        Ok(result)
    }
    fn list<R>(&self, items: &[Handle], run: impl FnOnce(Handle) -> Result<R>) -> Result<R> {
        // SAFETY: All input arrays are alive until the callback returns. The
        // vector owns copies of the handles and the new graph owns its inputs.
        let list = unsafe { (self.ctx.api.vector_array_new_data)(items.as_ptr(), items.len()) };
        if list.0.is_null() {
            return Err(failed());
        }
        let result = run(list);
        unsafe { (self.ctx.api.vector_array_free)(list) };
        result
    }
    fn scalar(&self, value: f32) -> Result<Self> {
        Self::upload(&self.ctx, &[value], &[])
    }
    fn cast(&self, dtype: i32) -> Result<Self> {
        self.op(|api, out, s| unsafe { (api.astype)(out, self.id, dtype, s) })
    }
    fn read(&self) -> Result<Vec<f32>> {
        let result = self.cast(FLOAT)?.op_contiguous()?;
        result.eval(true)?;
        let api = result.ctx.api;
        // SAFETY: contiguous row-major float32, evaluated on this same thread.
        // The returned pointer remains borrowed only during the owned copy.
        unsafe {
            let n = (api.array_size)(result.id);
            if n == 0 || n > 6 * 2049 * 174 * 4 || (api.array_dtype)(result.id) != FLOAT {
                return Err(failed());
            }
            let data = (api.array_data_float32)(result.id);
            if data.is_null() {
                return Err(failed());
            }
            Ok(std::slice::from_raw_parts(data, n).to_vec())
        }
    }
    fn op_contiguous(&self) -> Result<Self> {
        self.op(|api, out, s| unsafe { (api.contiguous)(out, self.id, false, s) })
    }
}
