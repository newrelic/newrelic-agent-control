//! Micro-benchmarks of the pure, CPU-bound part of applying a remote config: parsing the YAML
//! values and parsing agent type definitions. The end to end apply path (including interpolation
//! and rendering, which need a registry and value providers) is covered by the `ac-bench`
//! scenarios and the profiling scripts under `scripts/bench`.
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use newrelic_agent_control::agent_type::definition::AgentTypeDefinition;
use newrelic_agent_control::values::yaml_config::YAMLConfig;
use std::fmt::Write;
use std::hint::black_box;

const AGENT_COUNTS: [usize; 4] = [1, 10, 50, 200];

fn agents_config(count: usize) -> String {
    let mut yaml = String::from("agents:\n");
    for index in 0..count {
        let _ = writeln!(
            yaml,
            "  bench-agent-{index}:\n    agent_type: \"newrelic/com.newrelic.infrastructure:0.1.0\""
        );
    }
    yaml
}

fn parse_remote_config(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_remote_config");
    for count in AGENT_COUNTS {
        let yaml = agents_config(count);
        group.bench_with_input(BenchmarkId::from_parameter(count), &yaml, |b, yaml| {
            b.iter(|| YAMLConfig::try_from(black_box(yaml.as_str())).unwrap());
        });
    }
    group.finish();
}

fn merge_remote_configs(c: &mut Criterion) {
    let mut group = c.benchmark_group("append_remote_configs");
    for count in AGENT_COUNTS {
        let base = YAMLConfig::try_from(agents_config(count).as_str()).unwrap();
        let extra = YAMLConfig::try_from("extra_key: value\n").unwrap();
        group.bench_with_input(BenchmarkId::from_parameter(count), &count, |b, _| {
            b.iter(|| {
                YAMLConfig::try_append(black_box(base.clone()), black_box(extra.clone())).unwrap()
            });
        });
    }
    group.finish();
}

fn parse_agent_type(c: &mut Criterion) {
    let types: [(&str, &[u8]); 2] = [
        (
            "infrastructure",
            include_bytes!(
                "../agent-type-registry/newrelic/host-linux-com.newrelic.infrastructure-0.1.0.yaml"
            ),
        ),
        (
            "otel_collector",
            include_bytes!(
                "../agent-type-registry/newrelic/host-linux-com.newrelic.opentelemetry.collector-0.1.0.yaml"
            ),
        ),
    ];
    let mut group = c.benchmark_group("parse_agent_type");
    for (name, content) in types {
        group.bench_function(name, |b| {
            b.iter(|| AgentTypeDefinition::from_slice(black_box(content)).unwrap());
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    parse_remote_config,
    merge_remote_configs,
    parse_agent_type
);
criterion_main!(benches);
