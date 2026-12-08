//! Measures what one `AgentSnapshot` copies, since the terminal frontend takes a
//! snapshot on every harness event — including every streamed delta.
//!
//! The numbers this prints are recorded in `docs/benchmarks/agent-snapshot.md`.

use std::sync::Arc;

use harness_core::api::{ModelId, ModelInfo, ToolDescriptor};

fn main() {
    let descriptors: Vec<ToolDescriptor> = (0..10)
        .map(|index| ToolDescriptor {
            name: format!("tool_{index}"),
            label: format!("Tool {index}"),
            description: "x".repeat(400),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
            }),
            execution_mode: None,
        })
        .collect();
    let prompt = "p".repeat(96 * 1024);
    let model = ModelInfo {
        id: ModelId::new("p", "m"),
        context_window: 200_000,
        display_name: "a model with a name".into(),
        ..ModelInfo::default()
    };
    let shared_prompt: Arc<str> = Arc::from(prompt.as_str());
    let shared_model = Arc::new(model.clone());
    let cached_descriptors = descriptors.clone();
    let iterations: u32 = 1000;

    // Before: the prompt, the model and every descriptor cloned per snapshot.
    let started = std::time::Instant::now();
    let mut sink = std::hint::black_box(0usize);
    for _ in 0..iterations {
        let tools = std::hint::black_box(&descriptors).clone();
        let system_prompt = std::hint::black_box(&prompt).clone();
        let model = std::hint::black_box(&model).clone();
        sink += tools.len() + system_prompt.len() + model.display_name.len();
    }
    println!("clone per snapshot: {:?}", started.elapsed() / iterations);

    // After: two refcount bumps and one descriptor-vector clone (the tools are a
    // `Vec` because invalidation rewrites it; the prompt and model are arcs).
    let started = std::time::Instant::now();
    for _ in 0..iterations {
        let tools = std::hint::black_box(&cached_descriptors).clone();
        let system_prompt = Arc::clone(std::hint::black_box(&shared_prompt));
        let model = Arc::clone(std::hint::black_box(&shared_model));
        sink += tools.len() + system_prompt.len() + model.display_name.len();
    }
    println!("share per snapshot: {:?}", started.elapsed() / iterations);
    std::hint::black_box(sink);
}
