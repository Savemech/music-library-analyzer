use anyhow::{Context, Result};
use chrono::Local;
use clap::Parser;
use colored::Colorize;
use dashmap::DashMap;
use humansize::{format_size, BINARY};
use indicatif::{ParallelProgressIterator, ProgressBar, ProgressStyle};
use num_format::{Locale, ToFormattedString};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use walkdir::WalkDir;

#[derive(Parser, Debug)]
#[command(name = "music-library-analyzer")]
#[command(about = "Analyze audio library quality and properties at maximum speed")]
struct Args {
    /// Path to music library
    #[arg(short, long)]
    path: PathBuf,

    /// Number of threads (defaults to all CPUs)
    #[arg(short, long)]
    threads: Option<usize>,

    /// Output directory for reports (default: current directory)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Show per-file details
    #[arg(short, long)]
    verbose: bool,

    /// Skip generating reports
    #[arg(long)]
    no_report: bool,
}

#[derive(Debug, Clone, Serialize)]
struct AudioInfo {
    path: String,
    format: String,
    codec: String,
    sample_rate: Option<u32>,
    bits_per_sample: Option<u32>,
    channels: Option<u32>,
    bitrate: Option<u32>,
    duration_secs: Option<f64>,
    file_size: u64,
}

#[derive(Debug, Default, Serialize)]
struct LibraryStats {
    total_files: usize,
    total_size: u64,
    total_duration_secs: f64,
    formats: HashMap<String, FormatStats>,
    codecs: HashMap<String, usize>,
    sample_rates: HashMap<u32, usize>,
    bit_depths: HashMap<u32, usize>,
    channels: HashMap<u32, usize>,
    bitrate_ranges: HashMap<String, usize>,
    errors: usize,
    error_files: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
struct FormatStats {
    count: usize,
    total_size: u64,
    total_duration_secs: f64,
}

// Audio file extensions we care about
const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "m4a", "aac", "wma", "aiff", "aif", "ape", "opus", "wv",
    "mpc", "mp4", "alac", "dsd", "dsf", "dff", "mka", "webm", "3gp",
];

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

fn get_format_from_extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_uppercase())
        .unwrap_or_else(|| "UNKNOWN".to_string())
}

fn bitrate_range(bitrate: u32) -> String {
    match bitrate / 1000 {
        0..=63 => "0-64 kbps".to_string(),
        64..=95 => "64-96 kbps".to_string(),
        96..=127 => "96-128 kbps".to_string(),
        128..=191 => "128-192 kbps".to_string(),
        192..=255 => "192-256 kbps".to_string(),
        256..=319 => "256-320 kbps".to_string(),
        320..=511 => "320-512 kbps".to_string(),
        512..=999 => "512-1000 kbps".to_string(),
        1000..=1999 => "1000-2000 kbps (HD)".to_string(),
        _ => "2000+ kbps (Hi-Res)".to_string(),
    }
}

fn analyze_file(path: &Path) -> Result<AudioInfo> {
    let file_size = std::fs::metadata(path)
        .with_context(|| format!("Failed to get metadata for {:?}", path))?
        .len();

    let format = get_format_from_extension(path);

    let file = File::open(path).with_context(|| format!("Failed to open {:?}", path))?;

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let format_opts = FormatOptions {
        enable_gapless: false,
        ..Default::default()
    };
    let metadata_opts = MetadataOptions::default();

    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &format_opts, &metadata_opts)
        .with_context(|| format!("Failed to probe {:?}", path))?;

    let format_reader = probed.format;

    // Get the first audio track
    let track = format_reader
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow::anyhow!("No audio tracks found in {:?}", path))?;

    let params: &CodecParameters = &track.codec_params;

    let codec = symphonia::default::get_codecs()
        .get_codec(params.codec)
        .map(|d| d.short_name.to_string())
        .unwrap_or_else(|| format!("Unknown ({:?})", params.codec));

    let sample_rate = params.sample_rate;
    let bits_per_sample = params.bits_per_sample;
    let channels = params.channels.map(|c| c.count() as u32);

    // Calculate duration
    let duration_secs = if let (Some(tb), Some(n_frames)) = (params.time_base, params.n_frames) {
        Some(tb.calc_time(n_frames).seconds as f64 + tb.calc_time(n_frames).frac)
    } else {
        None
    };

    // Calculate/estimate bitrate
    let bitrate = if let Some(dur) = duration_secs {
        if dur > 0.0 {
            Some((file_size as f64 * 8.0 / dur) as u32)
        } else {
            None
        }
    } else {
        None
    };

    Ok(AudioInfo {
        path: path.to_string_lossy().to_string(),
        format,
        codec,
        sample_rate,
        bits_per_sample,
        channels,
        bitrate,
        duration_secs,
        file_size,
    })
}

fn collect_audio_files(root: &Path, pb: &ProgressBar) -> Vec<PathBuf> {
    pb.set_message("Scanning for audio files...");

    let files: Vec<PathBuf> = WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| is_audio_file(e.path()))
        .map(|e| e.path().to_path_buf())
        .collect();

    pb.finish_with_message(format!("Found {} audio files", files.len()));
    files
}

fn format_duration(secs: f64) -> String {
    let total_secs = secs as u64;
    let days = total_secs / 86400;
    let hours = (total_secs % 86400) / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;

    if days > 0 {
        format!("{}d {}h {}m {}s", days, hours, minutes, seconds)
    } else if hours > 0 {
        format!("{}h {}m {}s", hours, minutes, seconds)
    } else {
        format!("{}m {}s", minutes, seconds)
    }
}

fn generate_html_report(
    stats: &LibraryStats,
    library_path: &str,
    analysis_time_secs: f64,
) -> String {
    let mut format_rows = String::new();
    let mut format_vec: Vec<_> = stats.formats.iter().collect();
    format_vec.sort_by(|a, b| b.1.count.cmp(&a.1.count));
    for (fmt, fstats) in format_vec {
        let percentage = (fstats.count as f64 / stats.total_files as f64) * 100.0;
        format_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{:.1}%</td><td>{}</td><td>{}</td></tr>\n",
            fmt,
            fstats.count.to_formatted_string(&Locale::en),
            percentage,
            format_size(fstats.total_size, BINARY),
            format_duration(fstats.total_duration_secs)
        ));
    }

    let mut codec_rows = String::new();
    let mut codec_vec: Vec<_> = stats.codecs.iter().collect();
    codec_vec.sort_by(|a, b| b.1.cmp(a.1));
    for (codec, count) in codec_vec.iter().take(15) {
        let percentage = (**count as f64 / stats.total_files as f64) * 100.0;
        codec_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{:.1}%</td></tr>\n",
            codec,
            count.to_formatted_string(&Locale::en),
            percentage
        ));
    }

    let mut sr_rows = String::new();
    let mut sr_vec: Vec<_> = stats.sample_rates.iter().collect();
    sr_vec.sort_by(|a, b| b.0.cmp(a.0));
    for (sr, count) in sr_vec {
        let percentage = (*count as f64 / stats.total_files as f64) * 100.0;
        let quality = match *sr {
            r if r >= 96000 => "hi-res",
            r if r >= 48000 => "hd",
            44100 => "cd",
            _ => "low",
        };
        sr_rows.push_str(&format!(
            "<tr class=\"{}\"><td>{} Hz</td><td>{}</td><td>{:.1}%</td></tr>\n",
            quality,
            sr.to_formatted_string(&Locale::en),
            count.to_formatted_string(&Locale::en),
            percentage
        ));
    }

    let mut bd_rows = String::new();
    let mut bd_vec: Vec<_> = stats.bit_depths.iter().collect();
    bd_vec.sort_by(|a, b| b.0.cmp(a.0));
    for (bd, count) in bd_vec {
        let percentage = (*count as f64 / stats.total_files as f64) * 100.0;
        let quality = match *bd {
            32 => "hi-res",
            24 => "hi-res",
            16 => "cd",
            _ => "",
        };
        bd_rows.push_str(&format!(
            "<tr class=\"{}\"><td>{}-bit</td><td>{}</td><td>{:.1}%</td></tr>\n",
            quality,
            bd,
            count.to_formatted_string(&Locale::en),
            percentage
        ));
    }

    let mut ch_rows = String::new();
    let mut ch_vec: Vec<_> = stats.channels.iter().collect();
    ch_vec.sort_by(|a, b| b.1.cmp(a.1));
    for (ch, count) in ch_vec {
        let percentage = (*count as f64 / stats.total_files as f64) * 100.0;
        let desc = match *ch {
            1 => "Mono",
            2 => "Stereo",
            6 => "5.1 Surround",
            8 => "7.1 Surround",
            _ => "Multi-channel",
        };
        ch_rows.push_str(&format!(
            "<tr><td>{} ({})</td><td>{}</td><td>{:.1}%</td></tr>\n",
            ch,
            desc,
            count.to_formatted_string(&Locale::en),
            percentage
        ));
    }

    let bitrate_order = [
        "0-64 kbps",
        "64-96 kbps",
        "96-128 kbps",
        "128-192 kbps",
        "192-256 kbps",
        "256-320 kbps",
        "320-512 kbps",
        "512-1000 kbps",
        "1000-2000 kbps (HD)",
        "2000+ kbps (Hi-Res)",
    ];
    let mut bitrate_rows = String::new();
    let max_bitrate_count = stats.bitrate_ranges.values().max().copied().unwrap_or(1) as f64;
    for range in bitrate_order {
        if let Some(count) = stats.bitrate_ranges.get(range) {
            let percentage = (*count as f64 / stats.total_files as f64) * 100.0;
            let bar_width = (*count as f64 / max_bitrate_count) * 100.0;
            bitrate_rows.push_str(&format!(
                r#"<tr><td>{}</td><td>{}</td><td>{:.1}%</td><td><div class="bar" style="width: {:.0}%"></div></td></tr>"#,
                range,
                count.to_formatted_string(&Locale::en),
                percentage,
                bar_width
            ));
            bitrate_rows.push('\n');
        }
    }

    let hires_count: usize = stats.sample_rates.iter().filter(|(sr, _)| **sr >= 96000).map(|(_, c)| c).sum();
    let hd_count: usize = stats.sample_rates.iter().filter(|(sr, _)| **sr >= 48000 && **sr < 96000).map(|(_, c)| c).sum();
    let cd_count: usize = stats.sample_rates.iter().filter(|(sr, _)| **sr == 44100).map(|(_, c)| c).sum();
    let lossless_formats = ["FLAC", "WAV", "AIFF", "AIF", "APE", "WV", "ALAC", "DSD", "DSF", "DFF"];
    let lossless_count: usize = stats.formats.iter().filter(|(f, _)| lossless_formats.contains(&f.as_str())).map(|(_, s)| s.count).sum();
    let lossless_pct = (lossless_count as f64 / stats.total_files as f64) * 100.0;

    let error_list = if stats.errors > 0 {
        let mut list = String::from("<h2>Failed Files</h2><ul class=\"error-list\">\n");
        for path in stats.error_files.iter().take(100) {
            list.push_str(&format!("<li>{}</li>\n", html_escape(path)));
        }
        if stats.errors > 100 {
            list.push_str(&format!("<li>... and {} more</li>\n", stats.errors - 100));
        }
        list.push_str("</ul>\n");
        list
    } else {
        String::new()
    };

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Music Library Analysis Report</title>
    <style>
        :root {{
            --bg: #1a1a2e;
            --card-bg: #16213e;
            --text: #eee;
            --text-muted: #888;
            --accent: #0f3460;
            --highlight: #e94560;
            --green: #4ade80;
            --cyan: #22d3ee;
            --yellow: #fbbf24;
        }}
        * {{ box-sizing: border-box; margin: 0; padding: 0; }}
        body {{
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, Oxygen, Ubuntu, sans-serif;
            background: var(--bg);
            color: var(--text);
            line-height: 1.6;
            padding: 2rem;
        }}
        .container {{ max-width: 1400px; margin: 0 auto; }}
        h1 {{ color: var(--highlight); margin-bottom: 0.5rem; font-size: 2rem; }}
        h2 {{ color: var(--cyan); margin: 1.5rem 0 1rem; font-size: 1.3rem; border-bottom: 1px solid var(--accent); padding-bottom: 0.5rem; }}
        .meta {{ color: var(--text-muted); margin-bottom: 2rem; }}
        .grid {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(300px, 1fr)); gap: 1.5rem; }}
        .card {{
            background: var(--card-bg);
            border-radius: 8px;
            padding: 1.5rem;
            box-shadow: 0 4px 6px rgba(0,0,0,0.3);
        }}
        .card h3 {{ color: var(--cyan); margin-bottom: 1rem; font-size: 1.1rem; }}
        .stat {{ font-size: 2rem; font-weight: bold; color: var(--green); }}
        .stat-label {{ color: var(--text-muted); font-size: 0.9rem; }}
        table {{ width: 100%; border-collapse: collapse; margin-top: 0.5rem; }}
        th, td {{ padding: 0.5rem; text-align: left; border-bottom: 1px solid var(--accent); }}
        th {{ color: var(--text-muted); font-weight: normal; font-size: 0.85rem; }}
        tr.hi-res td {{ color: var(--green); }}
        tr.hd td {{ color: var(--cyan); }}
        tr.cd td {{ color: var(--text); }}
        tr.low td {{ color: var(--highlight); }}
        .bar {{ height: 20px; background: linear-gradient(90deg, var(--cyan), var(--green)); border-radius: 3px; }}
        .summary-grid {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(200px, 1fr)); gap: 1rem; margin: 1rem 0; }}
        .summary-item {{ background: var(--accent); padding: 1rem; border-radius: 6px; text-align: center; }}
        .summary-item .value {{ font-size: 1.5rem; font-weight: bold; }}
        .summary-item.hires .value {{ color: var(--green); }}
        .summary-item.hd .value {{ color: var(--cyan); }}
        .summary-item.cd .value {{ color: var(--text); }}
        .summary-item.lossless .value {{ color: var(--yellow); }}
        .error-list {{ list-style: none; max-height: 300px; overflow-y: auto; font-size: 0.85rem; color: var(--highlight); }}
        .error-list li {{ padding: 0.25rem 0; border-bottom: 1px solid var(--accent); word-break: break-all; }}
    </style>
</head>
<body>
    <div class="container">
        <h1>Music Library Analysis Report</h1>
        <p class="meta">
            Path: {library_path}<br>
            Generated: {timestamp}<br>
            Analysis time: {analysis_time:.2}s ({files_per_sec:.0} files/sec)
        </p>

        <div class="grid">
            <div class="card">
                <h3>Total Files</h3>
                <div class="stat">{total_files}</div>
            </div>
            <div class="card">
                <h3>Total Size</h3>
                <div class="stat">{total_size}</div>
            </div>
            <div class="card">
                <h3>Total Duration</h3>
                <div class="stat">{total_duration}</div>
            </div>
            <div class="card">
                <h3>Errors</h3>
                <div class="stat" style="color: {error_color}">{errors}</div>
            </div>
        </div>

        <h2>Quality Summary</h2>
        <div class="summary-grid">
            <div class="summary-item hires">
                <div class="value">{hires_count}</div>
                <div class="stat-label">Hi-Res (96kHz+)</div>
            </div>
            <div class="summary-item hd">
                <div class="value">{hd_count}</div>
                <div class="stat-label">HD (48kHz)</div>
            </div>
            <div class="summary-item cd">
                <div class="value">{cd_count}</div>
                <div class="stat-label">CD Quality (44.1kHz)</div>
            </div>
            <div class="summary-item lossless">
                <div class="value">{lossless_count} ({lossless_pct:.1}%)</div>
                <div class="stat-label">Lossless Formats</div>
            </div>
        </div>

        <div class="grid">
            <div class="card">
                <h3>Format Breakdown</h3>
                <table>
                    <tr><th>Format</th><th>Count</th><th>%</th><th>Size</th><th>Duration</th></tr>
                    {format_rows}
                </table>
            </div>
            <div class="card">
                <h3>Codecs</h3>
                <table>
                    <tr><th>Codec</th><th>Count</th><th>%</th></tr>
                    {codec_rows}
                </table>
            </div>
        </div>

        <div class="grid">
            <div class="card">
                <h3>Sample Rates</h3>
                <table>
                    <tr><th>Rate</th><th>Count</th><th>%</th></tr>
                    {sr_rows}
                </table>
            </div>
            <div class="card">
                <h3>Bit Depths</h3>
                <table>
                    <tr><th>Depth</th><th>Count</th><th>%</th></tr>
                    {bd_rows}
                </table>
            </div>
            <div class="card">
                <h3>Channels</h3>
                <table>
                    <tr><th>Channels</th><th>Count</th><th>%</th></tr>
                    {ch_rows}
                </table>
            </div>
        </div>

        <h2>Bitrate Distribution</h2>
        <div class="card">
            <table>
                <tr><th>Range</th><th>Count</th><th>%</th><th>Distribution</th></tr>
                {bitrate_rows}
            </table>
        </div>

        {error_list}
    </div>
</body>
</html>
"##,
        library_path = html_escape(library_path),
        timestamp = Local::now().format("%Y-%m-%d %H:%M:%S"),
        analysis_time = analysis_time_secs,
        files_per_sec = stats.total_files as f64 / analysis_time_secs,
        total_files = stats.total_files.to_formatted_string(&Locale::en),
        total_size = format_size(stats.total_size, BINARY),
        total_duration = format_duration(stats.total_duration_secs),
        errors = stats.errors.to_formatted_string(&Locale::en),
        error_color = if stats.errors > 0 { "var(--highlight)" } else { "var(--green)" },
        hires_count = hires_count.to_formatted_string(&Locale::en),
        hd_count = hd_count.to_formatted_string(&Locale::en),
        cd_count = cd_count.to_formatted_string(&Locale::en),
        lossless_count = lossless_count.to_formatted_string(&Locale::en),
        lossless_pct = lossless_pct,
        format_rows = format_rows,
        codec_rows = codec_rows,
        sr_rows = sr_rows,
        bd_rows = bd_rows,
        ch_rows = ch_rows,
        bitrate_rows = bitrate_rows,
        error_list = error_list,
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn main() -> Result<()> {
    let args = Args::parse();

    // Set thread pool size
    if let Some(threads) = args.threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .context("Failed to set thread count")?;
    }

    let num_threads = rayon::current_num_threads();
    println!("\n[*] Music Library Analyzer");
    println!("{}", "=".repeat(50));
    println!("Path: {}", args.path.display().to_string().cyan());
    println!("Threads: {}", num_threads.to_string().green());
    println!();

    let start = Instant::now();

    // Phase 1: Collect files
    let scan_pb = ProgressBar::new_spinner();
    scan_pb.set_style(
        ProgressStyle::default_spinner()
            .template("{spinner:.green} {msg}")
            .unwrap(),
    );
    scan_pb.enable_steady_tick(Duration::from_millis(100));

    let files = collect_audio_files(&args.path, &scan_pb);
    let total_files = files.len();

    if total_files == 0 {
        println!("{}", "No audio files found!".red());
        return Ok(());
    }

    println!(
        "\nAnalyzing {} files...\n",
        total_files.to_formatted_string(&Locale::en).green()
    );

    // Phase 2: Analyze in parallel with progress bar
    let pb = ProgressBar::new(total_files as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({per_sec}) {msg}",
            )
            .unwrap()
            .progress_chars("█▓▒░ "),
    );

    // Concurrent stats collection
    let formats: DashMap<String, FormatStats> = DashMap::new();
    let codecs: DashMap<String, usize> = DashMap::new();
    let sample_rates: DashMap<u32, usize> = DashMap::new();
    let bit_depths: DashMap<u32, usize> = DashMap::new();
    let channels: DashMap<u32, usize> = DashMap::new();
    let bitrate_ranges: DashMap<String, usize> = DashMap::new();

    let total_size = AtomicU64::new(0);
    let total_duration = AtomicU64::new(0); // Store as microseconds
    let error_count = AtomicUsize::new(0);
    let error_files: DashMap<usize, String> = DashMap::new();

    files
        .par_iter()
        .progress_with(pb.clone())
        .for_each(|path| {
            // Catch panics from symphonia (some formats like MKV can panic)
            let path_clone = path.clone();
            let result = panic::catch_unwind(panic::AssertUnwindSafe(|| analyze_file(&path_clone)));

            let analysis_result = match result {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("Panic during analysis")),
            };

            match analysis_result {
                Ok(info) => {
                    // Update format stats
                    formats
                        .entry(info.format.clone())
                        .and_modify(|s| {
                            s.count += 1;
                            s.total_size += info.file_size;
                            s.total_duration_secs += info.duration_secs.unwrap_or(0.0);
                        })
                        .or_insert_with(|| FormatStats {
                            count: 1,
                            total_size: info.file_size,
                            total_duration_secs: info.duration_secs.unwrap_or(0.0),
                        });

                    // Update codec stats
                    *codecs.entry(info.codec).or_insert(0) += 1;

                    // Update sample rate stats
                    if let Some(sr) = info.sample_rate {
                        *sample_rates.entry(sr).or_insert(0) += 1;
                    }

                    // Update bit depth stats
                    if let Some(bd) = info.bits_per_sample {
                        *bit_depths.entry(bd).or_insert(0) += 1;
                    }

                    // Update channel stats
                    if let Some(ch) = info.channels {
                        *channels.entry(ch).or_insert(0) += 1;
                    }

                    // Update bitrate ranges
                    if let Some(br) = info.bitrate {
                        *bitrate_ranges.entry(bitrate_range(br)).or_insert(0) += 1;
                    }

                    total_size.fetch_add(info.file_size, Ordering::Relaxed);
                    if let Some(dur) = info.duration_secs {
                        total_duration.fetch_add((dur * 1_000_000.0) as u64, Ordering::Relaxed);
                    }
                }
                Err(_e) => {
                    let idx = error_count.fetch_add(1, Ordering::Relaxed);
                    if idx < 100 {
                        // Only store first 100 errors
                        error_files.insert(idx, path.to_string_lossy().to_string());
                    }
                }
            }
        });

    pb.finish_with_message("Analysis complete!");

    let elapsed = start.elapsed();

    // Convert DashMaps to regular HashMaps for the report
    let formats_map: HashMap<String, FormatStats> =
        formats.into_iter().collect();
    let codecs_map: HashMap<String, usize> = codecs.into_iter().collect();
    let sample_rates_map: HashMap<u32, usize> = sample_rates.into_iter().collect();
    let bit_depths_map: HashMap<u32, usize> = bit_depths.into_iter().collect();
    let channels_map: HashMap<u32, usize> = channels.into_iter().collect();
    let bitrate_ranges_map: HashMap<String, usize> = bitrate_ranges.into_iter().collect();

    let errors = error_count.load(Ordering::Relaxed);
    let error_files_vec: Vec<String> = error_files
        .into_iter()
        .map(|(_, v)| v)
        .collect();

    let total_duration_secs = total_duration.load(Ordering::Relaxed) as f64 / 1_000_000.0;

    let stats = LibraryStats {
        total_files,
        total_size: total_size.load(Ordering::Relaxed),
        total_duration_secs,
        formats: formats_map.clone(),
        codecs: codecs_map.clone(),
        sample_rates: sample_rates_map.clone(),
        bit_depths: bit_depths_map.clone(),
        channels: channels_map.clone(),
        bitrate_ranges: bitrate_ranges_map.clone(),
        errors,
        error_files: error_files_vec.clone(),
    };

    // Print report
    println!("\n{}", "═".repeat(60));
    println!(
        "{}",
        " MUSIC LIBRARY ANALYSIS REPORT ".on_blue().white().bold()
    );
    println!("{}\n", "═".repeat(60));

    // Overview
    println!("{}", "OVERVIEW".bold().underline());
    println!(
        "  Total files analyzed: {}",
        total_files.to_formatted_string(&Locale::en).green()
    );
    println!(
        "  Total size: {}",
        format_size(stats.total_size, BINARY).cyan()
    );
    println!(
        "  Total duration: {}",
        format_duration(stats.total_duration_secs).yellow()
    );
    println!(
        "  Analysis time: {:.2}s ({:.0} files/sec)",
        elapsed.as_secs_f64(),
        total_files as f64 / elapsed.as_secs_f64()
    );
    if errors > 0 {
        println!("  Errors: {}", errors.to_string().red());
    }
    println!();

    // Format breakdown
    println!("{}", "FORMAT BREAKDOWN".bold().underline());
    let mut format_vec: Vec<_> = formats_map.iter().collect();
    format_vec.sort_by(|a, b| b.1.count.cmp(&a.1.count));
    for (fmt, stats) in format_vec {
        let percentage = (stats.count as f64 / total_files as f64) * 100.0;
        println!(
            "  {:8} {:>8} files ({:>5.1}%) | {} | {}",
            fmt.cyan(),
            stats.count.to_formatted_string(&Locale::en),
            percentage,
            format_size(stats.total_size, BINARY),
            format_duration(stats.total_duration_secs)
        );
    }
    println!();

    // Codecs
    println!("{}", "CODECS".bold().underline());
    let mut codec_vec: Vec<_> = codecs_map.iter().collect();
    codec_vec.sort_by(|a, b| b.1.cmp(a.1));
    for (codec, count) in codec_vec.iter().take(10) {
        let percentage = (**count as f64 / total_files as f64) * 100.0;
        println!(
            "  {:20} {:>8} files ({:>5.1}%)",
            codec.yellow(),
            count.to_formatted_string(&Locale::en),
            percentage
        );
    }
    println!();

    // Sample Rates
    println!("{}", "SAMPLE RATES".bold().underline());
    let mut sr_vec: Vec<_> = sample_rates_map.iter().collect();
    sr_vec.sort_by(|a, b| b.0.cmp(a.0)); // Sort by sample rate descending
    for (sr, count) in sr_vec {
        let percentage = (*count as f64 / total_files as f64) * 100.0;
        let quality = match *sr {
            r if r >= 96000 => "Hi-Res".green(),
            r if r >= 48000 => "HD".cyan(),
            44100 => "CD".white(),
            _ => "Low".red(),
        };
        println!(
            "  {:>8} Hz {:>8} files ({:>5.1}%) [{}]",
            sr.to_formatted_string(&Locale::en),
            count.to_formatted_string(&Locale::en),
            percentage,
            quality
        );
    }
    println!();

    // Bit Depths
    println!("{}", "BIT DEPTHS".bold().underline());
    let mut bd_vec: Vec<_> = bit_depths_map.iter().collect();
    bd_vec.sort_by(|a, b| b.0.cmp(a.0));
    for (bd, count) in bd_vec {
        let percentage = (*count as f64 / total_files as f64) * 100.0;
        let quality = match *bd {
            32 => "Studio/Float".green(),
            24 => "Hi-Res".green(),
            16 => "CD".white(),
            _ => "Other".yellow(),
        };
        println!(
            "  {:>8}-bit {:>8} files ({:>5.1}%) [{}]",
            bd,
            count.to_formatted_string(&Locale::en),
            percentage,
            quality
        );
    }
    println!();

    // Channels
    println!("{}", "CHANNELS".bold().underline());
    let mut ch_vec: Vec<_> = channels_map.iter().collect();
    ch_vec.sort_by(|a, b| b.1.cmp(a.1));
    for (ch, count) in ch_vec {
        let percentage = (*count as f64 / total_files as f64) * 100.0;
        let desc = match *ch {
            1 => "Mono",
            2 => "Stereo",
            6 => "5.1 Surround",
            8 => "7.1 Surround",
            _ => "Multi-channel",
        };
        println!(
            "  {:>2} ch ({:12}) {:>8} files ({:>5.1}%)",
            ch,
            desc,
            count.to_formatted_string(&Locale::en),
            percentage
        );
    }
    println!();

    // Bitrate Distribution
    println!("{}", "BITRATE DISTRIBUTION".bold().underline());
    let bitrate_order = [
        "0-64 kbps",
        "64-96 kbps",
        "96-128 kbps",
        "128-192 kbps",
        "192-256 kbps",
        "256-320 kbps",
        "320-512 kbps",
        "512-1000 kbps",
        "1000-2000 kbps (HD)",
        "2000+ kbps (Hi-Res)",
    ];
    for range in bitrate_order {
        if let Some(count) = bitrate_ranges_map.get(range) {
            let percentage = (*count as f64 / total_files as f64) * 100.0;
            let bar_len = (percentage / 2.0) as usize;
            let bar: String = "█".repeat(bar_len);
            println!(
                "  {:24} {:>8} ({:>5.1}%) {}",
                range,
                count.to_formatted_string(&Locale::en),
                percentage,
                bar.cyan()
            );
        }
    }
    println!();

    // Quality Summary
    println!("{}", "QUALITY SUMMARY".bold().underline());

    let hires_count: usize = sample_rates_map
        .iter()
        .filter(|(sr, _)| **sr >= 96000)
        .map(|(_, c)| c)
        .sum();
    let hd_count: usize = sample_rates_map
        .iter()
        .filter(|(sr, _)| **sr >= 48000 && **sr < 96000)
        .map(|(_, c)| c)
        .sum();
    let cd_count: usize = sample_rates_map
        .iter()
        .filter(|(sr, _)| **sr == 44100)
        .map(|(_, c)| c)
        .sum();

    let lossless_formats = ["FLAC", "WAV", "AIFF", "AIF", "APE", "WV", "ALAC", "DSD", "DSF", "DFF"];
    let lossless_count: usize = formats_map
        .iter()
        .filter(|(f, _)| lossless_formats.contains(&f.as_str()))
        .map(|(_, s)| s.count)
        .sum();

    println!(
        "  Hi-Res Audio (96kHz+):  {} files",
        hires_count.to_formatted_string(&Locale::en).green()
    );
    println!(
        "  HD Audio (48kHz):       {} files",
        hd_count.to_formatted_string(&Locale::en).cyan()
    );
    println!(
        "  CD Quality (44.1kHz):   {} files",
        cd_count.to_formatted_string(&Locale::en).white()
    );
    println!(
        "  Lossless formats:       {} files ({:.1}%)",
        lossless_count.to_formatted_string(&Locale::en).green(),
        (lossless_count as f64 / total_files as f64) * 100.0
    );
    println!();

    // Error files (if any and verbose)
    if errors > 0 && args.verbose {
        println!("{}", "FAILED FILES (first 100)".bold().underline().red());
        for path in error_files_vec.iter().take(100) {
            println!("  {}", path);
        }
        println!();
    }

    // Save reports
    if !args.no_report {
        let output_dir = args.output.unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&output_dir)?;

        let timestamp = Local::now().format("%Y%m%d_%H%M%S");

        // Save JSON report
        let json_path = output_dir.join(format!("music_report_{}.json", timestamp));
        let json = serde_json::to_string_pretty(&stats)?;
        std::fs::write(&json_path, json)?;
        println!(
            "JSON report: {}",
            json_path.display().to_string().green()
        );

        // Save HTML report
        let html_path = output_dir.join(format!("music_report_{}.html", timestamp));
        let html = generate_html_report(&stats, &args.path.to_string_lossy(), elapsed.as_secs_f64());
        let mut html_file = File::create(&html_path)?;
        html_file.write_all(html.as_bytes())?;
        println!(
            "HTML report: {}",
            html_path.display().to_string().green()
        );
    }

    println!("{}", "═".repeat(60));

    Ok(())
}
