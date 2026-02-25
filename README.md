# Music Library Analyzer

A high-performance command-line tool for analyzing audio library quality and properties. Built in Rust with parallel processing, it scans thousands of audio files per second and generates detailed interactive reports.

## Features

- **Parallel analysis** using all available CPU cores via Rayon
- **21 audio formats** supported (MP3, FLAC, WAV, OGG, M4A, AAC, OPUS, APE, WV, DSD, and more)
- **Quality classification** - Hi-Res, HD, CD Quality, and Lossless detection
- **Interactive HTML report** with expandable sections, search/filter, and sorting
- **JSON export** for programmatic consumption
- **Panic-safe** - gracefully handles corrupted or malformed files
- **Progress bar** with real-time throughput display

## Quick Start

```bash
# Build
cargo build --release

# Analyze a music library
./target/release/music-library-analyzer --path /path/to/music

# With options
./target/release/music-library-analyzer \
  --path /path/to/music \
  --threads 8 \
  --output ./reports \
  --verbose
```

## CLI Options

| Option | Short | Description |
|--------|-------|-------------|
| `--path` | `-p` | Path to music library (required) |
| `--threads` | `-t` | Number of threads (default: all CPUs) |
| `--output` | `-o` | Output directory for reports (default: current dir) |
| `--verbose` | `-v` | Show per-file details and error paths |
| `--no-report` | | Skip generating HTML/JSON reports |

## Report Output

The analyzer produces:

- **Terminal output** - color-coded summary with format breakdown, codecs, sample rates, bit depths, channels, bitrate distribution, and quality summary
- **HTML report** (`music_report_<timestamp>.html`) - interactive dark-themed dashboard with drill-down capability per format and bitrate range
- **JSON report** (`music_report_<timestamp>.json`) - complete structured data for further processing

## Architecture (C4 Model)

### Level 1: System Context

Shows how the Music Library Analyzer fits into the user's workflow.

```mermaid
C4Context
    title System Context - Music Library Analyzer

    Person(user, "User", "Music collector / audiophile who wants to understand their library")
    System(analyzer, "Music Library Analyzer", "CLI tool that scans audio files and produces quality analysis reports")
    System_Ext(filesystem, "File System", "Local or network-mounted music library")
    System_Ext(browser, "Web Browser", "Renders interactive HTML reports")

    Rel(user, analyzer, "Runs with --path flag")
    Rel(analyzer, filesystem, "Reads audio files")
    Rel(analyzer, user, "Terminal output + HTML/JSON reports")
    Rel(user, browser, "Opens HTML report")
```

```
┌──────────┐         ┌──────────────────────────┐         ┌─────────────┐
│          │  runs   │   Music Library Analyzer  │  reads  │             │
│   User   │────────>│                          │────────>│ File System │
│          │<────────│  CLI tool: scans audio   │         │  (music     │
│          │ reports │  files, produces quality  │         │   library)  │
└──────────┘         │  analysis reports        │         └─────────────┘
     │               └──────────────────────────┘
     │ opens
     v
┌──────────┐
│  Browser │
│  (HTML   │
│  report) │
└──────────┘
```

### Level 2: Container Diagram

Shows the major runtime components within the analyzer.

```mermaid
C4Container
    title Container Diagram - Music Library Analyzer

    Person(user, "User")

    System_Boundary(analyzer, "Music Library Analyzer") {
        Container(cli, "CLI Interface", "clap", "Parses arguments and orchestrates the pipeline")
        Container(scanner, "File Scanner", "walkdir", "Recursively discovers audio files by extension")
        Container(engine, "Analysis Engine", "rayon + symphonia", "Parallel audio file probing and metadata extraction")
        Container(aggregator, "Stats Aggregator", "dashmap + atomics", "Thread-safe concurrent statistics collection")
        Container(terminal, "Terminal Reporter", "colored + num-format", "Formatted color-coded console output")
        Container(html_gen, "HTML Generator", "String templating", "Produces interactive dark-themed dashboard")
        Container(json_gen, "JSON Serializer", "serde_json", "Structured data export")
    }

    System_Ext(fs, "File System")

    Rel(user, cli, "Invokes")
    Rel(cli, scanner, "Passes library path")
    Rel(scanner, fs, "Walks directory tree")
    Rel(cli, engine, "Passes file list")
    Rel(engine, fs, "Reads audio file headers")
    Rel(engine, aggregator, "Streams AudioInfo results")
    Rel(aggregator, terminal, "Provides LibraryStats")
    Rel(aggregator, html_gen, "Provides LibraryStats")
    Rel(aggregator, json_gen, "Provides LibraryStats")
```

```
┌─ Music Library Analyzer ──────────────────────────────────────────────────────┐
│                                                                               │
│  ┌─────────────┐    ┌──────────────┐    ┌──────────────────────────────────┐  │
│  │ CLI Interface│───>│ File Scanner │───>│       Analysis Engine           │  │
│  │   (clap)     │    │  (walkdir)   │    │   (rayon + symphonia)          │  │
│  └──────┬───────┘    └──────────────┘    │                                │  │
│         │                                │  ┌────────┐ ┌────────┐ ┌────┐ │  │
│         │                                │  │Thread 1│ │Thread 2│ │ .. │ │  │
│         │                                │  └───┬────┘ └───┬────┘ └──┬─┘ │  │
│         │                                └──────┼──────────┼─────────┼───┘  │
│         │                                       │          │         │      │
│         │                                       v          v         v      │
│         │                                ┌──────────────────────────────┐   │
│         │                                │    Stats Aggregator         │   │
│         │                                │  (dashmap + atomics)        │   │
│         │                                └──────────┬─────────────────┘   │
│         │                                           │                      │
│         v                            ┌──────────────┼──────────────┐       │
│  ┌──────────────┐  ┌────────────────┐│ ┌────────────v───────────┐  │       │
│  │   Terminal   │<─┤                ││ │    HTML Generator      │  │       │
│  │   Reporter   │  │  LibraryStats  ││ │  (interactive report)  │  │       │
│  └──────────────┘  │                ││ └────────────────────────┘  │       │
│                    │                ││ ┌────────────────────────┐  │       │
│                    └────────────────┘│ │   JSON Serializer      │  │       │
│                                      │ │  (serde_json)          │  │       │
│                                      │ └────────────────────────┘  │       │
│                                      └─────────────────────────────┘       │
└───────────────────────────────────────────────────────────────────────────────┘
```

### Level 3: Component Diagram

Details the core data flow and key data structures.

```mermaid
C4Component
    title Component Diagram - Analysis Engine

    Component(walker, "WalkDir Iterator", "Recursive directory traversal with symlink following")
    Component(filter, "Extension Filter", "Matches against 21 known audio extensions")
    Component(probe, "Symphonia Prober", "Format detection, codec identification, metadata extraction")
    Component(panic_guard, "Panic Guard", "catch_unwind wrapper for crash-safe parsing")
    Component(audio_info, "AudioInfo", "Struct: format, codec, sample_rate, bits_per_sample, channels, bitrate, duration, file_size")
    Component(dashmap_agg, "DashMap Aggregator", "Concurrent hashmaps: formats, codecs, sample_rates, bit_depths, channels, bitrate_ranges")
    Component(atomic_agg, "Atomic Counters", "total_size (AtomicU64), total_duration (AtomicU64), error_count (AtomicUsize)")
    Component(stats, "LibraryStats", "Final aggregated report structure with per-file detail collections")

    Rel(walker, filter, "Yields paths")
    Rel(filter, probe, "Audio files only")
    Rel(probe, panic_guard, "Wrapped in catch_unwind")
    Rel(panic_guard, audio_info, "Produces")
    Rel(audio_info, dashmap_agg, "Updates concurrently")
    Rel(audio_info, atomic_agg, "Increments atomically")
    Rel(dashmap_agg, stats, "Collected into HashMap")
    Rel(atomic_agg, stats, "Loaded into final struct")
```

```
Directory Path
     │
     v
┌─────────────┐     ┌──────────────────┐     ┌─────────────────────┐
│   WalkDir   │────>│ Extension Filter │────>│   Symphonia Prober  │
│  Iterator   │     │ (21 audio exts)  │     │  (format detection, │
└─────────────┘     └──────────────────┘     │   codec ID, meta)   │
                                              └─────────┬───────────┘
                                                        │
                                              ┌─────────v───────────┐
                                              │    Panic Guard      │
                                              │  (catch_unwind)     │
                                              └─────────┬───────────┘
                                                        │
                                              ┌─────────v───────────┐
                                              │     AudioInfo       │
                                              │  format, codec,     │
                                              │  sample_rate, bps,  │
                                              │  channels, bitrate, │
                                              │  duration, size     │
                                              └────┬────────────┬───┘
                                                   │            │
                                    ┌──────────────v──┐   ┌─────v──────────┐
                                    │ DashMap Aggreg. │   │ Atomic Counters│
                                    │ formats, codecs │   │ total_size     │
                                    │ sample_rates,   │   │ total_duration │
                                    │ bit_depths,     │   │ error_count    │
                                    │ bitrate_ranges  │   │                │
                                    └────────┬────────┘   └──────┬─────────┘
                                             │                   │
                                             v                   v
                                    ┌────────────────────────────────────┐
                                    │          LibraryStats              │
                                    │  (final aggregated report struct)  │
                                    └────────────────────────────────────┘
```

## Supported Audio Formats

| Lossless | Lossy | Container |
|----------|-------|-----------|
| FLAC | MP3 | M4A |
| WAV | OGG | MKA |
| AIFF/AIF | AAC | WebM |
| APE | OPUS | 3GP |
| WavPack (.wv) | WMA | MP4 |
| DSD/DSF/DFF | MPC | |
| ALAC | | |

## How It Works

1. **Scan** - Recursively walks the directory tree, filtering files by audio extension
2. **Analyze** - Distributes files across all CPU cores using Rayon's parallel iterator; each file is probed by Symphonia to extract codec parameters (sample rate, bit depth, channels, duration)
3. **Aggregate** - Results stream into lock-free concurrent data structures (DashMap for categorized counts, AtomicU64/AtomicUsize for totals)
4. **Report** - Aggregated stats are rendered to terminal (with ANSI colors), an interactive HTML dashboard, and a JSON file

## Building from Source

```bash
# Debug build
cargo build

# Optimized release build (recommended - uses LTO)
cargo build --release
```

The release profile enables Link-Time Optimization, single codegen unit, and max optimization level for best throughput.

## License

MIT
