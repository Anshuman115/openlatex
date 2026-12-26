use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

#[repr(C)]
pub struct Buffer {
    pub data: *mut u8,
    pub length: usize,
}
fn buffer(bytes: Vec<u8>) -> Buffer {
    let mut bytes = bytes.into_boxed_slice();
    let result = Buffer {
        data: bytes.as_mut_ptr(),
        length: bytes.len(),
    };
    std::mem::forget(bytes);
    result
}
fn encoded<T: Serialize>(value: &T) -> Buffer {
    buffer(serde_json::to_vec(value).unwrap_or_else(|_| {
        b"{\"error\":{\"code\":\"internal\",\"message\":\"Response encoding failed\"}}".to_vec()
    }))
}
fn guarded(action: impl FnOnce() -> Result<Buffer>) -> Buffer {
    match catch_unwind(AssertUnwindSafe(action)) {
        Ok(Ok(value)) => value,
        Ok(Err(value)) => encoded(&serde_json::json!({"error": value})),
        Err(_) => encoded(
            &serde_json::json!({"error":{"code":"internal","message":"Worker panic was contained"}}),
        ),
    }
}
unsafe fn bytes<'a>(data: *const u8, length: usize, limit: usize) -> Result<&'a [u8]> {
    if data.is_null() || length == 0 || length > limit {
        return Err(error("invalidRequest", "Missing or oversized FFI input"));
    }
    Ok(unsafe { slice::from_raw_parts(data, length) })
}
unsafe fn parse<T: serde::de::DeserializeOwned>(data: *const u8, length: usize) -> Result<T> {
    serde_json::from_slice(unsafe { bytes(data, length, MAX_REQUEST_BYTES)? })
        .map_err(|e| error("invalidRequest", e.to_string()))
}

#[unsafe(no_mangle)]
pub extern "C" fn ol_worker_create() -> *mut Worker {
    Box::into_raw(Box::new(Worker::new()))
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ol_worker_destroy(worker: *mut Worker) {
    if !worker.is_null() {
        drop(unsafe { Box::from_raw(worker) });
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ol_worker_cancel(worker: *const Worker) {
    if let Some(worker) = unsafe { worker.as_ref() } {
        worker.cancel();
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ol_worker_buffer_free(value: Buffer) {
    if !value.data.is_null() {
        drop(unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(value.data, value.length))
        });
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ol_worker_validate(data: *const u8, length: usize) -> Buffer {
    guarded(|| {
        let request: Request = unsafe { parse(data, length)? };
        request.validate()?;
        Ok(encoded(&serde_json::json!({"ok": true})))
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ol_worker_stage(
    worker: *const Worker,
    request: *const u8,
    request_length: usize,
    source: *const u8,
    source_length: usize,
    job: *const u8,
    job_length: usize,
) -> Buffer {
    guarded(|| {
        let worker = unsafe { worker.as_ref() }
            .ok_or_else(|| error("invalidRequest", "Missing worker handle"))?;
        let request: Request = unsafe { parse(request, request_length)? };
        let source = std::str::from_utf8(unsafe { bytes(source, source_length, 4096)? })
            .map_err(|_| error("invalidPath", "Invalid source path encoding"))?;
        let job = std::str::from_utf8(unsafe { bytes(job, job_length, 4096)? })
            .map_err(|_| error("invalidPath", "Invalid job path encoding"))?;
        stage_cancellable(
            Path::new(source),
            Path::new(job),
            &request,
            Some(&worker.cancelled),
        )?;
        Ok(encoded(&serde_json::json!({"ok": true})))
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ol_worker_run(
    worker: *const Worker,
    request: *const u8,
    request_length: usize,
    context: *const u8,
    context_length: usize,
) -> Buffer {
    guarded(|| {
        let worker = unsafe { worker.as_ref() }
            .ok_or_else(|| error("invalidRequest", "Missing worker handle"))?;
        let request: Request = unsafe { parse(request, request_length)? };
        let context: TrustedContext = unsafe { parse(context, context_length)? };
        Ok(encoded(&worker.run(&request, &context)))
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ol_worker_artifact_take(worker: *const Worker, index: usize) -> Buffer {
    match catch_unwind(AssertUnwindSafe(|| {
        let worker = (unsafe { worker.as_ref() })?;
        worker
            .artifacts
            .lock()
            .ok()?
            .get_mut(index)
            .map(std::mem::take)
    })) {
        Ok(Some(bytes)) => buffer(bytes),
        _ => Buffer {
            data: std::ptr::null_mut(),
            length: 0,
        },
    }
}
