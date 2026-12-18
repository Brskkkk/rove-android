use std::{hint::black_box, time::Instant};
fn main() {
    for n in [100, 500, 3000] {
        let items: Vec<usize> = (0..n).map(|i| (i * 37) % 300).collect();
        let mut v = Vec::new();
        let mut seen = vec![0u8; 300];
        for (name, mode) in [("old", false), ("new", true), ("new", true), ("old", false)] {
            let t = Instant::now();
            for _ in 0..100000 {
                v.clear();
                v.extend_from_slice(black_box(&items));
                if mode && v.len() > 300 {
                    seen.fill(0);
                    v.retain(|&i| {
                        let first = seen[i] == 0;
                        seen[i] = 1;
                        first
                    });
                }
                v.sort_unstable();
                v.dedup();
                black_box(&v);
            }
            println!("{n} {name}: {:.1}ms", t.elapsed().as_secs_f64() * 1000.0);
        }
    }
}
