//! Generates compute workgroup dimensions on the GPU and consumes them indirectly.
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

    // This first pipeline writes the indirect dispatch triplet directly on the GPU.
    let argument_shader = r#"
struct Params { x: u32, y: u32, z: u32, _padding: u32, };
@group(0) @binding(0) var<storage, read_write> arguments: array<u32>;
@group(0) @binding(1) var<uniform> params: Params;
@compute @workgroup_size(1)
fn main() {
    arguments[0] = params.x;
    arguments[1] = params.y;
    arguments[2] = params.z;
}
"#;
    let argument_writer = block_on(GpuComputePipeline::new_with_storage_bindings(
        &context,
        "indirect argument writer",
        argument_shader,
        "main",
        1,
        16,
    ))?;

    let input: Vec<u32> = (0..4096).collect();
    let source = GpuComputeBuffer::from_u32(&context, &input)?;
    let destination = GpuComputeBuffer::from_u32(&context, &[0; 4096])?;
    // GpuComputeBuffer includes STORAGE and INDIRECT usage, so a shader can
    // produce the dispatch arguments without a CPU readback or re-upload.
    let indirect_arguments = GpuComputeBuffer::from_u32(&context, &[0, 0, 0])?;

    let mut dimensions = [0_u8; 16];
    dimensions[0..4].copy_from_slice(&(input.len().div_ceil(64) as u32).to_le_bytes());
    dimensions[4..8].copy_from_slice(&1_u32.to_le_bytes());
    dimensions[8..12].copy_from_slice(&1_u32.to_le_bytes());
    argument_writer.dispatch_buffers(&context, &[&indirect_arguments], &dimensions, [1, 1, 1])?;

    let consumer_shader = r#"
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
    let consumer = block_on(GpuComputePipeline::new_with_storage_bindings(
        &context,
        "indirect compute consumer",
        consumer_shader,
        "main",
        2,
        8,
    ))?;
    let mut parameters = [0_u8; 8];
    parameters[..4].copy_from_slice(&42_u32.to_le_bytes());
    parameters[4..].copy_from_slice(&(input.len() as u32).to_le_bytes());

    // Queue ordering ensures the producer dispatch completes before this
    // indirect command consumes its generated workgroup dimensions.
    consumer.dispatch_buffers_indirect(
        &context,
        &[&source, &destination],
        &parameters,
        &indirect_arguments,
        0,
    )?;

    // Readback is intentionally synchronous and is used here only for verification.
    let output = destination.read_u32(&context)?;
    let expected: Vec<u32> = input.iter().map(|value| value + 42).collect();
    assert_eq!(output, expected);
    println!(
        "Indirectly dispatched {} values without CPU-side argument readback.",
        output.len()
    );
    Ok(())
}
