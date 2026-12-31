/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Fuzz targets for the modules `tests/fuzz/run.sh` exercises, mirroring the five C drivers
//! under `tests/fuzz/fuzz_*.c`: LML rendering, WebSocket frame parsing, the telnet filter and
//! charset converter, bad-word matching, and the text measurement/SGR helpers.
//!
//! The C drivers are libFuzzer programs. On stable Rust there is no libFuzzer runtime here, so
//! the harness reads the same corpus directories seeded by `tests/fuzz/run.sh` and runs a
//! deterministic mutation loop for `FUZZ_SECONDS` per target. Inputs that panic are written to
//! `FUZZ_OUT/crash-<target>` before the test aborts.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Rng(u64);

impl Rng {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        Rng(nanos ^ ((std::process::id() as u64) << 32) ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

fn corpus_dir(target: &str) -> PathBuf {
    match std::env::var_os("FUZZ_CORPUS") {
        Some(dir) => PathBuf::from(dir),
        None => std::env::temp_dir()
            .join("lbbs-fuzz")
            .join(format!("corpus_{target}")),
    }
}

fn out_dir() -> PathBuf {
    match std::env::var_os("FUZZ_OUT") {
        Some(dir) => PathBuf::from(dir),
        None => std::env::temp_dir().join("lbbs-fuzz"),
    }
}

fn load_seeds(target: &str) -> Vec<Vec<u8>> {
    let dir = corpus_dir(target);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    paths.sort();
    let mut seeds: Vec<Vec<u8>> = paths
        .into_iter()
        .filter_map(|path| std::fs::read(path).ok())
        .map(|data| data[..data.len().min(4096)].to_vec())
        .collect();
    if seeds.is_empty() {
        seeds.push(Vec::new());
    }
    seeds
}

fn mutate(buf: &mut Vec<u8>, rng: &mut Rng) {
    let rounds = 1 + rng.below(8);
    for _ in 0..rounds {
        match rng.below(6) {
            0 if !buf.is_empty() => {
                let at = rng.below(buf.len());
                buf[at] ^= 1u8 << rng.below(8);
            }
            1 if !buf.is_empty() => {
                let at = rng.below(buf.len());
                buf[at] = rng.next() as u8;
            }
            2 => {
                let at = rng.below(buf.len() + 1);
                buf.insert(at, rng.next() as u8);
            }
            3 if !buf.is_empty() => {
                let at = rng.below(buf.len());
                buf.remove(at);
            }
            4 if !buf.is_empty() => {
                let at = rng.below(buf.len());
                let byte = buf[at];
                let at = rng.below(buf.len() + 1);
                buf.insert(at, byte);
            }
            _ if buf.len() >= 2 => {
                let a = rng.below(buf.len());
                let b = rng.below(buf.len());
                buf.swap(a, b);
            }
            _ => {}
        }
        if buf.len() > 4096 {
            buf.truncate(4096);
        }
    }
}

fn invoke<F: FnMut(&[u8])>(target: &str, data: &[u8], run: &mut F) {
    if catch_unwind(AssertUnwindSafe(|| run(data))).is_err() {
        let path = out_dir().join(format!("crash-{target}"));
        let _ = std::fs::write(&path, data);
        panic!(
            "fuzz_{target}: input panicked; artifact saved to {}",
            path.display()
        );
    }
}

fn run_fuzz<F: FnMut(&[u8])>(target: &str, mut run: F) {
    let seconds: u64 = std::env::var("FUZZ_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let seeds = load_seeds(target);
    for seed in &seeds {
        invoke(target, seed, &mut run);
    }
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut rng = Rng::new();
    let mut count = seeds.len();
    while Instant::now() < deadline {
        let mut data = seeds[rng.below(seeds.len())].clone();
        mutate(&mut data, &mut rng);
        invoke(target, &data, &mut run);
        count += 1;
    }
    println!("fuzz_{target}: {count} inputs in {seconds}s");
}

fn ws_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

#[test]
#[ignore = "run through tests/fuzz/run.sh"]
fn fuzz_lml() {
    run_fuzz("lml", |data| {
        if data.is_empty() {
            return;
        }
        let mut input = &data[..data.len().min(4096)];
        if let Some(pos) = input.iter().position(|&b| b == 0) {
            input = &input[..pos];
        }
        let width = if data.len() > 1 { data[1] as i64 } else { 0 };
        let out_len = 4 * 1024 * 1024;
        let _ = crate::lml::render(input, out_len, 80, true, true);
        let _ = crate::lml::render(input, out_len, width, false, true);
        let _ = crate::lml::render(input, 64, width, data[0] & 1 != 0, true);
    });
}

#[test]
#[ignore = "run through tests/fuzz/run.sh"]
fn fuzz_ws() {
    let rt = ws_runtime();
    run_fuzz("ws", |data| {
        if data.is_empty() || data.len() > 65536 {
            return;
        }
        rt.block_on(async {
            let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
                return;
            };
            let Ok(addr) = listener.local_addr() else {
                return;
            };
            let Ok(mut client) = tokio::net::TcpStream::connect(addr).await else {
                return;
            };
            let Ok((mut server, _)) = listener.accept().await else {
                return;
            };
            // C writes into one end of a socketpair and reads the other; shutting down the
            // write half after the input gives the parser an EOF instead of a timed wait.
            use tokio::io::AsyncWriteExt as _;
            if client.write_all(data).await.is_err() {
                return;
            }
            let _ = client.shutdown().await;
            let mut codec = crate::ws::Codec::default();
            let mut out = [0u8; 512];
            for _ in 0..1024 {
                match tokio::time::timeout(
                    Duration::from_millis(100),
                    codec.read(&mut server, &mut out),
                )
                .await
                {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });
    });
}

#[test]
#[ignore = "run through tests/fuzz/run.sh"]
fn fuzz_io() {
    let rt = ws_runtime();
    run_fuzz("io", |data| {
        if data.is_empty() || data.len() > 65536 {
            return;
        }
        let split = if data.len() > 1 {
            data[1] as usize % data.len()
        } else {
            data.len()
        };
        let size = crate::term::ScreenSize::new();
        let term = crate::term::ClientTerm::new();
        let mut filter = crate::term::TelnetFilter::default();
        let mut buf = data.to_vec();
        let first = filter.filter(&mut buf[..split], &size, &term);
        assert!(first <= split);
        let second = filter.filter(&mut buf[split..], &size, &term);
        assert!(second <= data.len() - split);

        if data.len() < 3 {
            return;
        }
        let chunk = data[2] as usize % 32 + 1;
        rt.block_on(async {
            for charset in [crate::term::Charset::Gbk, crate::term::Charset::Utf8] {
                let (end, _peer) = crate::term::Pipe::new();
                let mut terminal = crate::term::Terminal::new(crate::term::ByteIo::Pipe(end));
                terminal.set_charset(charset);
                for part in data.chunks(chunk) {
                    let _ = terminal.fuzz_push(part);
                }
            }
            let (end, mut peer) = crate::term::Pipe::new();
            let mut terminal = crate::term::Terminal::new(crate::term::ByteIo::Pipe(end));
            terminal.set_charset(crate::term::Charset::Gbk);
            for part in data.chunks(chunk) {
                terminal.print_bytes(part);
                let _ = terminal.flush().await;
                let _ = peer.take_available();
            }
        });
    });
}

#[test]
#[ignore = "run through tests/fuzz/run.sh"]
fn fuzz_bwf() {
    let path = std::env::temp_dir().join(format!("lbbs_fuzz_bwf_pat_{}.txt", std::process::id()));
    run_fuzz("bwf", |data| {
        if data.is_empty() {
            return;
        }
        if std::fs::write(&path, data).is_err() {
            return;
        }
        if let Ok(bwf) = crate::bwf::Badwords::load(&path) {
            let len = data.len().min(4096);
            let mut text = data[..len].to_vec();
            let _ = bwf.mask(&mut text, b'*');
        }
        let _ = std::fs::remove_file(&path);
    });
    let _ = std::fs::remove_file(&path);
}

#[test]
#[ignore = "run through tests/fuzz/run.sh"]
fn fuzz_str_process() {
    run_fuzz("str_process", |data| {
        if data.len() < 4 {
            return;
        }
        let len = (data.len() - 3).min(8191);
        let line = &data[3..3 + len];
        let max_display_len = data[0] as usize % 130;
        let skip_ctrl = data[1] & 1 != 0;
        let fixed = data[2] & 1 != 0;

        let _ = crate::text::display_width(line, skip_ctrl, fixed);
        let _ = crate::text::split_line(line, max_display_len, skip_ctrl, fixed);
        let _ = crate::text::split_data_lines(line, max_display_len, skip_ctrl, fixed, 64);
        let _ = crate::text::utf8_prefix(line, data[0] as usize % 40);

        let mut filtered = line.to_vec();
        crate::text::str_filter(&mut filtered, skip_ctrl);

        let pos = if len > 0 {
            data[1] as usize % (len + 1)
        } else {
            0
        };
        if let Some(sgr) = crate::text::sgr_scan(line, pos, fixed) {
            let _ = crate::text::sgr_prefix(&sgr);
        }
        let _ = crate::text::tz_colon(&String::from_utf8_lossy(line));
    });
}
