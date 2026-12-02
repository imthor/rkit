use criterion::{Criterion, criterion_group, criterion_main};
use rkit::cache::{Cache, CacheConfig};
use rkit::commands::ls::{WalkerConfig, list_repos_with_cache};
use std::env;
use std::hint::black_box;
use std::io;
use std::path::PathBuf;
use tempfile::tempdir;

fn bench_ls_command(c: &mut Criterion) {
    let project_root = match env::var("RKIT_BENCH_ROOT") {
        Ok(path) => PathBuf::from(path),
        Err(_) => match env::var("HOME") {
            Ok(home) => PathBuf::from(home).join("projects"),
            Err(_) => PathBuf::from("/tmp/rkit_bench"),
        },
    };

    let cache_dir = tempdir().expect("create temp dir for benchmark cache");
    let cache = Cache::with_config(CacheConfig {
        cache_path: Some(cache_dir.path().join("cache.json")),
        ..Default::default()
    });
    let config = WalkerConfig {
        use_cache: false,
        ..Default::default()
    };

    c.bench_function("ls_command_uncached", |b| {
        b.iter(|| {
            let mut sink = io::sink();
            list_repos_with_cache(
                black_box(&project_root),
                black_box(false),
                Some(config.clone()),
                &cache,
                &mut sink,
            )
        })
    });
}

criterion_group!(benches, bench_ls_command);
criterion_main!(benches);
