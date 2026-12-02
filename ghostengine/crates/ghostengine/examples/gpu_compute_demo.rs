//! Minimal adapter-backed example of GhostEngine's reusable WGSL compute API.
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use ghostengine::{GpuComputeBuffer, GpuComputePipeline, GpuContext, GpuRequestOptions};

struct ThreadWake(std::thread::Thread);
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}
fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let context = block_on(GpuContext::request(GpuRequestOptions::default()))?;
    println!("GPU adapter: {}", context.adapter_info().name);

    let shader = r#"
struct Params { value: u32, len: u32, };
@group(0) @binding(0) var<storage, read_write> data: array<u32>;
@group(0) @binding(1) var<uniform> params: Params;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.len) { return; }
    data[id.x] += params.value;
}
"#;

    let pipeline = block_on(GpuComputePipeline::new(
        &context,
        "GhostEngine compute demo",
        shader,
        "main",
    ))?;
    let values: Vec<u32> = (0..1024).collect();
    let buffer = GpuComputeBuffer::from_u32(&context, &values)?;
    pipeline.dispatch(
        &context,
        &buffer,
        42,
        [values.len().div_ceil(64) as u32, 1, 1],
    )?;

    // Readback intentionally waits for the GPU and is for this demo only.
    let result = buffer.read_u32(&context)?;
    assert_eq!(result[0], 42);
    assert_eq!(result[1023], 1065);
    println!("Processed {} values on the GPU.", result.len());
    Ok(())
}
