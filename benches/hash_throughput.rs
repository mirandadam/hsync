// Throughput of the supported hash algorithms, through the same hasher the transfer uses.
// Run with: cargo bench
use clap::ValueEnum;
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use hsync::pipeline::{create_hasher, HashAlgorithm};

fn bench_hashing(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_throughput");
    // Sizes from 1 KiB to the default block size (5 MiB)
    for (size, label) in [(1024, "1KiB"), (64 * 1024, "64KiB"), (1024 * 1024, "1MiB"), (5 * 1024 * 1024, "5MiB")] {
        let data = vec![0u8; size];
        group.throughput(Throughput::Bytes(size as u64));
        for &algo in HashAlgorithm::value_variants() {
            let name = format!("{:?}", algo).to_lowercase();
            group.bench_with_input(BenchmarkId::new(name, label), &data, |b, data| {
                b.iter(|| {
                    let mut hasher = create_hasher(algo);
                    hasher.update(data);
                    hasher.finalize()
                })
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_hashing);
criterion_main!(benches);
