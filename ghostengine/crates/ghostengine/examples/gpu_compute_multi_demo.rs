//! Demonstrates a WGSL compute pipeline with separate source and destination buffers.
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
struct Params { addend: u32, len: u32, };
@group(0) @binding(0) var<storage, read_write> source: array<u32>;
@group(0) @binding(1) var<storage, read_write> destination: array<u32>;
@group(0) @binding(2) var<uniform> params: Params;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.len) { return; }
    destination[id.x] = source[id.x] + params.addend;
}
"#;

    let pipeline = block_on(GpuComputePipeline::new_with_storage_bindings(
        &context,
        "GhostEngine multi-buffer compute demo",
        shader,
        "main",
        2,
        8,
    ))?;

    let input: Vec<u32> = (0..1024).collect();
    let source = GpuComputeBuffer::from_u32(&context, &input)?;
    let destination = GpuComputeBuffer::from_u32(&context, &[0; 1024])?;
    let mut parameters = [0_u8; 8];
    parameters[..4].copy_from_slice(&42_u32.to_le_bytes());
    parameters[4..].copy_from_slice(&(input.len() as u32).to_le_bytes());

    pipeline.dispatch_buffers(
        &context,
        &[&source, &destination],
        &parameters,
        [input.len().div_ceil(64) as u32, 1, 1],
    )?;

    // Readback intentionally waits for the GPU and is for this demo only.
    let output = destination.read_u32(&context)?;
    assert_eq!(output[0], 42);
    assert_eq!(output[1023], 1065);
    println!(
        "Processed {} values into a separate GPU buffer.",
        output.len()
    );
    Ok(())
}
