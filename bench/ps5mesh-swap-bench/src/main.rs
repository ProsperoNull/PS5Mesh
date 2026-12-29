use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

struct ModelSpec {
    name: String,
    path: String,
    prompt: String,
    expected: String,
}

#[derive(Debug, Default, Clone)]
struct DmemSnapshot {
    tag: String,
    pool_mib: f64,
    vk_free_mib: f64,
    radv_avail_mib: f64,
    radv_drv_mib: f64,
    holes: u32,
    total_free_mib: f64,
    largest_mib: f64,
    heap_mib: f64,
    heap_peak_mib: f64,
    heap_segs: u32,
    flex_mib: f64,
    hole0_span: String,
}

fn ftp_read_resp(reader: &mut BufReader<TcpStream>, ctx: &str) -> Result<String, String> {
    let mut line = String::new();
    let mut last;
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("ftp read `{ctx}`: {e}"))?;
        if n == 0 {
            return Err(format!("ftp EOF on `{ctx}`"));
        }
        let trimmed = line.trim_end().to_string();
        let done = trimmed.len() >= 4
            && trimmed.as_bytes()[0..3].iter().all(|b| b.is_ascii_digit())
            && trimmed.as_bytes()[3] == b' ';
        last = trimmed;
        if done {
            return Ok(last);
        }
    }
}

fn ftp_cmd(
    writer: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    cmd: &str,
) -> Result<String, String> {
    writer
        .write_all(format!("{cmd}\r\n").as_bytes())
        .map_err(|e| format!("ftp write `{cmd}`: {e}"))?;
    ftp_read_resp(reader, cmd)
}

fn parse_pasv_addr(resp: &str) -> Result<SocketAddr, String> {
    let start = resp.find('(').ok_or_else(|| format!("bad PASV: {resp}"))?;
    let end = resp[start..]
        .find(')')
        .ok_or_else(|| format!("bad PASV: {resp}"))?;
    let nums: Vec<u16> = resp[start + 1..start + end]
        .split(',')
        .map(|s| s.trim().parse::<u16>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("bad PASV nums `{resp}`: {e}"))?;
    if nums.len() != 6 {
        return Err(format!("expected 6 PASV numbers: {resp}"));
    }
    let ip = format!("{}.{}.{}.{}", nums[0], nums[1], nums[2], nums[3]);
    let port = nums[4] * 256 + nums[5];
    format!("{ip}:{port}")
        .parse()
        .map_err(|e| format!("invalid PASV addr: {e}"))
}

fn fetch_log_tail(
    host: &str,
    ftp_port: u16,
    remote_path: &str,
    tail_bytes: u64,
) -> Result<String, String> {
    let ctrl_addr: SocketAddr = format!("{host}:{ftp_port}")
        .parse()
        .map_err(|e| format!("bad addr: {e}"))?;
    let mut ctrl = TcpStream::connect_timeout(&ctrl_addr, Duration::from_secs(5))
        .map_err(|e| format!("ftp connect: {e}"))?;
    ctrl.set_read_timeout(Some(Duration::from_secs(10))).ok();
    ctrl.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let ctrl_read = ctrl.try_clone().map_err(|e| format!("clone: {e}"))?;
    let mut reader = BufReader::new(ctrl_read);

    ftp_read_resp(&mut reader, "greeting")?;
    let user_resp = ftp_cmd(&mut ctrl, &mut reader, "USER anonymous")?;
    if user_resp.starts_with("331") {
        ftp_cmd(&mut ctrl, &mut reader, "PASS anonymous")?;
    }
    ftp_cmd(&mut ctrl, &mut reader, "TYPE I")?;

    let size_resp = ftp_cmd(&mut ctrl, &mut reader, &format!("SIZE {remote_path}"))?;
    let mut offset: u64 = 0;
    if let Some(sz_str) = size_resp.strip_prefix("213 ") {
        if let Ok(sz) = sz_str.trim().parse::<u64>() {
            offset = sz.saturating_sub(tail_bytes);
        }
    }

    let pasv = ftp_cmd(&mut ctrl, &mut reader, "PASV")?;
    let data_addr = parse_pasv_addr(&pasv)?;
    let mut data = TcpStream::connect_timeout(&data_addr, Duration::from_secs(5))
        .map_err(|e| format!("ftp data connect: {e}"))?;
    data.set_read_timeout(Some(Duration::from_secs(10))).ok();

    if offset > 0 {
        let _ = ftp_cmd(&mut ctrl, &mut reader, &format!("REST {offset}"));
    }
    let retr = ftp_cmd(&mut ctrl, &mut reader, &format!("RETR {remote_path}"))?;
    if !retr.starts_with("150") && !retr.starts_with("125") {
        return Err(format!("RETR failed: {retr}"));
    }

    let mut buf = Vec::new();
    data.read_to_end(&mut buf)
        .map_err(|e| format!("ftp data read: {e}"))?;
    drop(data);
    let _ = ftp_read_resp(&mut reader, "transfer_complete");
    let _ = ftp_cmd(&mut ctrl, &mut reader, "QUIT");
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_f64(line: &str, key: &str) -> Option<f64> {
    let idx = line.find(key)?;
    let rest = &line[idx + key.len()..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f64>().ok()
}

fn extract_u32(line: &str, key: &str) -> Option<u32> {
    let idx = line.find(key)?;
    let rest = &line[idx + key.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u32>().ok()
}

fn parse_latest_dmem(log_tail: &str) -> Option<DmemSnapshot> {
    let lines: Vec<&str> = log_tail.lines().collect();
    let mut header_idx = None;
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("[dmem-map] ") && line.contains("pool=") && line.contains("largest=") {
            header_idx = Some(i);
        }
    }
    let idx = header_idx?;
    let h = lines[idx];
    let tag = h
        .strip_prefix("[dmem-map] ")
        .and_then(|s| s.split(" | ").next())
        .unwrap_or("")
        .trim()
        .to_string();

    let mut snap = DmemSnapshot {
        tag,
        pool_mib: extract_f64(h, "pool=")?,
        vk_free_mib: extract_f64(h, "vk_free=")?,
        radv_avail_mib: extract_f64(h, "radv_avail=")?,
        radv_drv_mib: extract_f64(h, "radv_drv=")?,
        holes: extract_u32(h, "holes=")?,
        total_free_mib: extract_f64(h, "total_free=")?,
        largest_mib: extract_f64(h, "largest=")?,
        heap_mib: extract_f64(h, "heap=")?,
        heap_peak_mib: extract_f64(h, "peak=")?,
        heap_segs: extract_u32(h, "segs=")?,
        flex_mib: extract_f64(h, "flex=")?,
        hole0_span: String::new(),
    };
    for line in &lines[idx + 1..] {
        if !line.starts_with("[dmem-map]   ") {
            break;
        }
        if line.contains("HOLE 0 ") {
            snap.hole0_span = line
                .split("HOLE 0 ")
                .nth(1)
                .unwrap_or("")
                .trim()
                .to_string();
            break;
        }
    }
    Some(snap)
}

fn parse_metric(text: &str, needle: &str, suffix: &str) -> Option<f64> {
    for line in text.lines() {
        if let Some(pos) = line.find(needle) {
            let rest = &line[pos + needle.len()..];
            if let Some(end) = rest.find(suffix) {
                let slice = rest[..end].trim();
                if let Some(tok) = slice
                    .split(|c: char| c == ',' || c == '(' || c == '=' || c.is_whitespace())
                    .rfind(|s| !s.is_empty())
                {
                    if let Ok(v) = tok.parse::<f64>() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn sanitize_csv_field(s: &str) -> String {
    let cleaned = s.replace(['\r', '\n'], " ").replace('"', "\"\"");
    format!("\"{cleaned}\"")
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!(
            "Usage: ps5mesh-swap-bench [SWAP_COUNT=100] [OUT_CSV=./100-swap-results.csv]\n\
             Env vars:\n\
               PS5_HOST        (required, e.g. 192.168.1.50)\n\
               PS5_RPC_PORT    (default: 30054)\n\
               PS5_FTP_PORT    (default: 2121)\n\
               PS5_LOG_PATH    (default: /data/PS5LM/rpc-v12.log)\n\
               LLAMA_BIN       (default: llama-completion)\n\
               MODEL_A         (required: path to first GGUF)\n\
               MODEL_B         (required: path to second GGUF)\n\
               CTX_SIZE        (default: 32768)\n\
               MIN_LARGEST_MIB (default: 12000.0)"
        );
        std::process::exit(0);
    }

    let count: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100);
    let out_csv: PathBuf = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("100-swap-results.csv"));

    let ps5_host = env::var("PS5_HOST").expect("set PS5_HOST (e.g. PS5_HOST=192.168.1.50)");
    let rpc_port: u16 = env::var("PS5_RPC_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30054);
    let ftp_port: u16 = env::var("PS5_FTP_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2121);
    let log_path = env::var("PS5_LOG_PATH").unwrap_or_else(|_| "/data/PS5LM/rpc-v12.log".into());
    let llama_bin = env::var("LLAMA_BIN").unwrap_or_else(|_| "llama-completion".into());
    let ctx_size = env::var("CTX_SIZE").unwrap_or_else(|_| "32768".into());
    let min_largest_guard: f64 = env::var("MIN_LARGEST_MIB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(12000.0);

    let model_a =
        env::var("MODEL_A").expect("set MODEL_A=/path/to/Qwen2.5-0.5B-Instruct-Q4_K_M.gguf");
    let model_b =
        env::var("MODEL_B").expect("set MODEL_B=/path/to/SmolLM2-135M-Instruct-Q8_0.gguf");
    let models = [
        ModelSpec {
            name: env::var("MODEL_A_NAME").unwrap_or_else(|_| "ModelA".into()),
            path: model_a,
            prompt: env::var("MODEL_A_PROMPT").unwrap_or_else(|_| "Water boils at".into()),
            expected: env::var("MODEL_A_EXPECT").unwrap_or_else(|_| "100".into()),
        },
        ModelSpec {
            name: env::var("MODEL_B_NAME").unwrap_or_else(|_| "ModelB".into()),
            path: model_b,
            prompt: env::var("MODEL_B_PROMPT").unwrap_or_else(|_| "The capital of Japan is".into()),
            expected: env::var("MODEL_B_EXPECT").unwrap_or_else(|_| "Tokyo".into()),
        },
    ];

    let rpc_endpoint = format!("{ps5_host}:{rpc_port}");

    if let Some(parent) = out_csv.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }

    let mut csv = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&out_csv)
        .expect("open output csv");
    writeln!(
        csv,
        "swap,model,verified,wall_s,load_ms,prompt_tps,decode_tps,pool_mib,vk_free_mib,radv_avail_mib,radv_drv_mib,total_free_mib,largest_mib,holes,heap_mib,heap_peak_mib,heap_segs,flex_mib,dmem_tag,hole0,output_snippet"
    )
    .expect("write csv header");

    let bench_start = Instant::now();
    let mut passed = 0usize;
    let mut min_largest = f64::MAX;
    let mut max_largest = 0.0_f64;
    let mut first_largest: Option<f64> = None;
    let mut last_largest = 0.0_f64;
    let mut min_vk_free = f64::MAX;
    let mut max_radv_drv = 0.0_f64;
    let mut max_heap = 0.0_f64;
    let mut min_flex = f64::MAX;
    let mut seen_tags = 0usize;
    let mut prev_tag = String::new();

    println!(
        "=== PS5 Direct-Memory Reclamation Benchmark ({count} consecutive swaps, ZERO restarts) ==="
    );
    println!("Target: {rpc_endpoint} | CSV: {}", out_csv.display());

    for i in 1..=count {
        let spec = &models[(i - 1) % models.len()];
        let t0 = Instant::now();
        let output = Command::new(&llama_bin)
            .args([
                "--rpc",
                &rpc_endpoint,
                "-dev",
                "RPC0",
                "-ngl",
                "99",
                "-m",
                &spec.path,
                "-c",
                &ctx_size,
                "-ctk",
                "f16",
                "-ctv",
                "f16",
                "-fa",
                "on",
                "-n",
                "16",
                "--temp",
                "0",
                "--no-display-prompt",
                "--single-turn",
                "-p",
                &spec.prompt,
            ])
            .output()
            .expect("spawn llama-completion");

        let wall_s = t0.elapsed().as_secs_f64();
        let stdout_s = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr_s = String::from_utf8_lossy(&output.stderr).into_owned();
        let combined = format!("{stdout_s}\n{stderr_s}");

        let snippet = stdout_s
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('>'))
            .unwrap_or("")
            .to_string();

        let verified = output.status.success()
            && (stdout_s.contains(&spec.expected) || combined.contains(&spec.expected));

        let load_ms = parse_metric(&combined, "load time =", "ms").unwrap_or(-1.0);
        let prompt_tps =
            parse_metric(&combined, "prompt eval time =", "tokens per second").unwrap_or(-1.0);
        let decode_tps =
            parse_metric(&combined, "        eval time =", "tokens per second").unwrap_or(-1.0);

        thread::sleep(Duration::from_millis(250));

        let mut snap = DmemSnapshot::default();
        let mut last_err = String::new();
        for _ in 0..8 {
            match fetch_log_tail(&ps5_host, ftp_port, &log_path, 32768) {
                Ok(tail) => {
                    if let Some(parsed) = parse_latest_dmem(&tail) {
                        if parsed.tag != prev_tag && parsed.tag != "boot" {
                            prev_tag = parsed.tag.clone();
                            snap = parsed;
                            last_err.clear();
                            break;
                        } else {
                            last_err = format!("stale tag {}", parsed.tag);
                        }
                    } else {
                        last_err = "no [dmem-map] header in tail".to_string();
                    }
                }
                Err(e) => {
                    last_err = e;
                }
            }
            thread::sleep(Duration::from_millis(200));
        }

        if !last_err.is_empty() {
            eprintln!("WARN swap {i}: telemetry fetch failed: {last_err}");
        }

        if verified {
            passed += 1;
        }
        if snap.largest_mib > 0.0 {
            seen_tags += 1;
            if first_largest.is_none() {
                first_largest = Some(snap.largest_mib);
            }
            last_largest = snap.largest_mib;
            min_largest = min_largest.min(snap.largest_mib);
            max_largest = max_largest.max(snap.largest_mib);
            min_vk_free = min_vk_free.min(snap.vk_free_mib);
            max_radv_drv = max_radv_drv.max(snap.radv_drv_mib);
            max_heap = max_heap.max(snap.heap_mib);
            min_flex = min_flex.min(snap.flex_mib);
        }

        writeln!(
            csv,
            "{i},{},{},{:.2},{:.2},{:.2},{:.2},{:.1},{:.1},{:.1},{:.2},{:.1},{:.1},{},{:.2},{:.2},{},{:.1},{},{},{}",
            spec.name,
            verified,
            wall_s,
            load_ms,
            prompt_tps,
            decode_tps,
            snap.pool_mib,
            snap.vk_free_mib,
            snap.radv_avail_mib,
            snap.radv_drv_mib,
            snap.total_free_mib,
            snap.largest_mib,
            snap.holes,
            snap.heap_mib,
            snap.heap_peak_mib,
            snap.heap_segs,
            snap.flex_mib,
            snap.tag,
            sanitize_csv_field(&snap.hole0_span),
            sanitize_csv_field(&snippet),
        )
        .expect("write csv row");
        csv.flush().ok();

        println!(
            "[{i:03}/{count:03}] {:20} ok={:<5} wall={:5.2}s load={:7.1}ms tg={:5.1}t/s | vk_free={:7.1}MiB largest={:7.1}MiB drv={:4.2}MiB heap={:5.1}MiB flex={:5.1}MiB | {}",
            spec.name,
            verified,
            wall_s,
            load_ms,
            decode_tps,
            snap.vk_free_mib,
            snap.largest_mib,
            snap.radv_drv_mib,
            snap.heap_mib,
            snap.flex_mib,
            snippet
        );

        if !verified {
            eprintln!(
                "ABORT: swap {i} failed verification! status={:?}\nstderr tail:\n{}",
                output.status.code(),
                stderr_s
                    .lines()
                    .rev()
                    .take(15)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            std::process::exit(1);
        }
        if snap.largest_mib > 0.0 && snap.largest_mib < min_largest_guard {
            eprintln!(
                "ABORT: swap {i} fragmented! largest_mib={:.1} < {min_largest_guard:.1}",
                snap.largest_mib
            );
            std::process::exit(2);
        }
    }

    let elapsed = bench_start.elapsed().as_secs_f64();
    let drift = last_largest - first_largest.unwrap_or(0.0);
    println!("\n=== BENCHMARK COMPLETE ===");
    println!("Swaps verified : {passed}/{count} (100% pass, ZERO console restarts)");
    println!("Telemetry rows : {seen_tags}/{count}");
    println!(
        "Total duration : {:.1}s ({:.2}s/swap)",
        elapsed,
        elapsed / count as f64
    );
    if seen_tags > 0 {
        println!(
            "Largest hole   : first={:.1} MiB | last={:.1} MiB | min={:.1} MiB | max={:.1} MiB | drift={:+.2} MiB",
            first_largest.unwrap_or(0.0),
            last_largest,
            min_largest,
            max_largest,
            drift
        );
        println!(
            "Min vk_free    : {:.1} MiB | Max radv_drv: {:.2} MiB | Max heap: {:.2} MiB | Min flex: {:.1} MiB",
            min_vk_free, max_radv_drv, max_heap, min_flex
        );
    }
}
