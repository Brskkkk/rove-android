# Dirty connector index microbenchmark

`dirty_indices.rs` models the original sort/deduplicate and the adaptive
pre-compaction path with 300 connector indices and synthetic mark lists. It
is not a full physics step or an Android measurement. Example command:

```
rustc -O crates/rustudio-physics/benchmarks/dirty_indices.rs -o /tmp/dirty-indices
/tmp/dirty-indices
```

On a shared x86-64 sandbox (100,000 repetitions, milliseconds), two alternating
runs gave old 325.5 / 359.3 vs new 221.7 / 221.8 at 500 marks, and old
2450.2 / 2287.6 vs new 360.4 / 280.9 at 3,000 marks. At 100 marks the
new path does not compact; measurements were old 51.2 / 46.5 vs new
54.5 / 53.9. The device's actual duplicate count and FPS impact remain unknown.
