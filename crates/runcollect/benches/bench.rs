//! Criterion benchmarks for `runcollect`, run by `just bench`.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};

fn placeholder(c: &mut Criterion) {
    c.bench_function("placeholder", |b| {
        b.iter(|| black_box(1_u64) + black_box(1_u64));
    });
}

criterion_group!(benches, placeholder);
criterion_main!(benches);
