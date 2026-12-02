//! End-to-end diagnostic comparing CPU u32 increments with GPU compute.
//! The GPU measurement includes dispatch submission and final readback; it is
//! not a device-only shader timing and should not be presented as a speedup
//! without repeating the workload on identified physical hardware.
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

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
    const ELEMENTS: usize = 1 << 20;
    const ITERATIONS: usize = 32;

    let context = block_on(GpuContext::request(GpuRequestOptions::default()))?;
    println!("Adapter: {}", context.adapter_info().name);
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
        "compute benchmark",
        shader,
        "main",
    ))?;
    let input = vec![0_u32; ELEMENTS];
    let buffer = GpuComputeBuffer::from_u32(&context, &input)?;
    let groups = ELEMENTS.div_ceil(64) as u32;

    let cpu_start = Instant::now();
    let mut cpu = input.clone();
    for _ in 0..ITERATIONS {
        for value in &mut cpu {
            *value += 1;
        }
    }
    let cpu_elapsed = cpu_start.elapsed();

    let gpu_start = Instant::now();
    for _ in 0..ITERATIONS {
        pipeline.dispatch(&context, &buffer, 1, [groups, 1, 1])?;
    }
    let gpu = buffer.read_u32(&context)?;
    let gpu_elapsed = gpu_start.elapsed();

    assert_eq!(gpu, cpu, "CPU and GPU compute results must match");
    println!("Elements: {ELEMENTS}, iterations: {ITERATIONS}");
    println!("CPU total: {cpu_elapsed:?}");
    println!("GPU dispatch + final readback: {gpu_elapsed:?}");
    println!("Parity: passed");
    Ok(())
}
