pub mod channel_map;
mod table;
mod unit_sql;

#[cfg(not(target_os = "emscripten"))]
use aim_telemetry::AimFile;
use channel_map::ChannelMap;
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use cosworth_telemetry::CosworthFile;
use duckdb_loadable_macros::duckdb_entrypoint_c_api_v2;
use duckdb_neo::extension::Extension;
use glob::glob;
use motec_telemetry::{
    motec_sidecar_path, write_motec_bytes, write_motec_ldx_bytes, MotecFile, MotecMetadata,
};
use motorsport_telemetry_core::{
    group_sessions, read_source_metadata, units, Channel, FileMetadata, SampleType, SourceRef,
    TelemetrySource, UnitSource,
};
use racelogic_telemetry::RacelogicFile;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use table::{
    BindInfo, ChunkWriter as DataChunkHandle, InitInfo, SqlType as LogicalTypeHandle,
    SqlType as LogicalTypeId, TableFunctionInfo, TelemetryTable,
};

pub(crate) const VECTOR_SIZE: u64 = 2048;
const SAMPLES_COLUMN_COUNT: u64 = 10;
const CHANNELS_COLUMN_COUNT: u64 = 15;
const SESSION_FIXED_COLUMNS: u64 = 11;

pub(crate) fn ty(id: LogicalTypeId) -> LogicalTypeHandle {
    id
}
fn named_string(bind: &BindInfo, name: &str) -> duckdb_neo::Result<Option<String>> {
    bind.get_named_parameter(name)
        .map(|v| v.get::<String>())
        .transpose()
        .map(Option::flatten)
}
fn named_i64(bind: &BindInfo, name: &str) -> duckdb_neo::Result<Option<i64>> {
    bind.get_named_parameter(name)
        .map(|v| v.get::<i64>())
        .transpose()
        .map(Option::flatten)
}
fn named_bool(bind: &BindInfo, name: &str) -> duckdb_neo::Result<Option<bool>> {
    bind.get_named_parameter(name)
        .map(|v| v.get::<bool>())
        .transpose()
        .map(Option::flatten)
}
fn named_string_list(bind: &BindInfo, name: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let Some(value) = bind.get_named_parameter(name) else {
        return Ok(Vec::new());
    };
    value
        .children()?
        .iter()
        .map(|cell| {
            cell.get::<String>()?
                .ok_or_else(|| "list entries must not be NULL".into())
        })
        .collect()
}

/// Read a SQL `VARCHAR[][]` named argument without introducing another mapping
/// language. Each inner list is one declarative row in the SQL file.
fn named_string_rows(
    bind: &BindInfo,
    name: &str,
    width: usize,
) -> Result<Vec<Vec<String>>, Box<dyn Error>> {
    let Some(value) = bind.get_named_parameter(name) else {
        return Ok(Vec::new());
    };
    let rows = value
        .children()?
        .iter()
        .map(|row| {
            row.children()?
                .iter()
                .map(|cell| {
                    cell.get::<String>()?
                        .ok_or_else(|| "mapping cells must not be NULL".into())
                })
                .collect::<Result<Vec<_>, Box<dyn Error>>>()
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    for (index, cells) in rows.iter().enumerate() {
        if cells.len() != width {
            return Err(format!(
                "{name} row {} must contain {width} strings, got {}",
                index + 1,
                cells.len()
            )
            .into());
        }
    }
    Ok(rows)
}

/// Read the `channel_map` named argument.
///
/// Accepts inline rules or a path to a rules file, so a team's mapping can
/// live in version control instead of being pasted into every query. A value
/// containing no `->` and naming an existing file is treated as a path.
fn named_channel_map(bind: &BindInfo) -> Result<ChannelMap, Box<dyn Error>> {
    let Some(value) = named_string(bind, "channel_map")? else {
        return Ok(ChannelMap::default());
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(ChannelMap::default());
    }
    if !trimmed.contains("->") && Path::new(trimmed).is_file() {
        let text = std::fs::read_to_string(trimmed)
            .map_err(|error| format!("cannot read channel_map file '{trimmed}': {error}"))?;
        return ChannelMap::parse(&text);
    }
    ChannelMap::parse(trimmed)
}
fn named_timestamp(bind: &BindInfo, name: &str) -> Result<Option<i64>, Box<dyn Error>> {
    let Some(value) = bind.get_named_parameter(name) else {
        return Ok(None);
    };
    let text = value.dbg_string()?;
    let micros = DateTime::parse_from_rfc3339(&text)
        .map(|value| value.timestamp_micros())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S%.f")
                .map(|value| value.and_utc().timestamp_micros())
        })
        .or_else(|_| {
            NaiveDate::parse_from_str(&text, "%Y-%m-%d").map(|value| {
                value
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_micros()
            })
        })
        .map_err(|_| format!("invalid {name} timestamp: {text}"))?;
    Ok(Some(micros))
}
fn projected(init: &InitInfo, total: u64) -> Vec<u64> {
    let cols = init.get_column_indices();
    if cols.is_empty() {
        (0..total).collect()
    } else {
        cols
    }
}
fn ceil_div(value: u64, divisor: u64) -> u64 {
    value.div_ceil(divisor)
}
fn worker_count(tasks: usize) -> u64 {
    let cpus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    tasks.min(cpus).max(1) as u64
}

fn normalized_channel_name(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn matching_channel(source: &dyn TelemetrySource, names: &[&str]) -> Option<usize> {
    source.channels().iter().position(|channel| {
        channel.sample_count > 0 && names.contains(&normalized_channel_name(&channel.name).as_str())
    })
}

fn parse_channel_filter(value: Option<&str>) -> HashSet<String> {
    value
        .unwrap_or("")
        .split(',')
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .collect()
}

fn expand_paths(pattern: &str) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    // One `{a,b,c}` alternation of extension tokens, e.g.
    // `**/*.{pds,ld,vbo,mp4,telemetry}`; the `glob` crate has no brace support.
    let expansion = pattern.find('{').and_then(|start| {
        let end = start + pattern[start..].find('}')?;
        let body = &pattern[start + 1..end];
        let tokens: Vec<&str> = body.split(',').map(str::trim).collect();
        tokens
            .iter()
            .all(|token| {
                !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
            })
            .then(|| (start, end + 1 - start, tokens))
    });
    let patterns = if let Some((start, width, extensions)) = expansion {
        extensions
            .into_iter()
            .map(|extension| {
                format!(
                    "{}{}{}",
                    &pattern[..start],
                    extension,
                    &pattern[start + width..]
                )
            })
            .collect()
    } else {
        vec![pattern.to_owned()]
    };
    let has_magic = pattern
        .bytes()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'{'));
    let mut paths = Vec::new();
    for candidate in patterns {
        if candidate
            .bytes()
            .any(|byte| matches!(byte, b'*' | b'?' | b'['))
        {
            paths.extend(
                glob(&candidate)?
                    .filter_map(Result::ok)
                    .filter(|path| path.is_file()),
            );
        } else {
            paths.push(PathBuf::from(candidate));
        }
    }
    if has_magic {
        paths.retain(|path| {
            matches!(
                path.extension()
                    .and_then(|value| value.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("pds" | "ld" | "vbo" | "mp4" | "telemetry")
            ) || is_jsonl_recording_path(path)
        });
    }
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return Err(format!("no telemetry files matched {pattern}").into());
    }
    Ok(paths)
}

#[derive(Clone)]
struct InputFile {
    source: SourceRef,
    create_date_micros: i64,
    modified_at_micros: i64,
}

impl Deref for InputFile {
    type Target = dyn motorsport_telemetry_core::TelemetrySource;
    fn deref(&self) -> &Self::Target {
        self.source.as_ref()
    }
}

#[derive(Clone, Copy)]
struct ReaderConfig {
    format: Option<&'static str>,
    session: bool,
}

fn system_time_micros(timestamp: Option<std::time::SystemTime>) -> i64 {
    timestamp
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_micros().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn file_timestamps(path: &Path) -> (i64, i64) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let modified = metadata.modified().ok();
    let created = metadata.created().ok().or(modified);
    (system_time_micros(created), system_time_micros(modified))
}

#[cfg(target_os = "emscripten")]
fn read_vfs(bind: &BindInfo, path: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    use duckdb_neo::file::{FileBuilder, FileSystem};
    let fs = FileSystem::new(bind.context)?;
    let file = FileBuilder::new(&fs, path)?.read().open()?;
    let mut bytes = vec![0; usize::try_from(file.size()?)?];
    file.read_exact_at(0, &mut bytes)?;
    Ok(bytes)
}

/// How much of a file a table function needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    /// Samples will be decoded: open the whole recording.
    Samples,
    /// Only channel names/units/rates/counts are read. A `.telemetry` MTJ is
    /// then served from its header line (`ch` directory) without touching
    /// the channel data; every other format opens as usual (vendor files are
    /// memory-mapped and cost nothing until decoded).
    ChannelDirectory,
}

/// A source that carries only what a `.telemetry` header states: channel
/// directory and identity. Decoding a sample from it yields NaN; it is never
/// handed to a sample-reading table function.
struct HeaderSource {
    path: String,
    format: &'static str,
    channels: Vec<Channel>,
}

impl TelemetrySource for HeaderSource {
    fn path(&self) -> &str {
        &self.path
    }
    fn format(&self) -> &'static str {
        self.format
    }
    fn channels(&self) -> &[Channel] {
        &self.channels
    }
    fn decode(&self, _: usize, _: usize, _: u64) -> f64 {
        f64::NAN
    }
}

fn open_paths(
    bind: &BindInfo,
    pattern: &str,
    required_format: Option<&str>,
    create_date_from: Option<i64>,
    create_date_to: Option<i64>,
) -> Result<Vec<InputFile>, Box<dyn Error>> {
    open_paths_with(
        bind,
        pattern,
        required_format,
        create_date_from,
        create_date_to,
        OpenMode::Samples,
    )
}

fn open_paths_with(
    _bind: &BindInfo,
    pattern: &str,
    required_format: Option<&str>,
    create_date_from: Option<i64>,
    create_date_to: Option<i64>,
    mode: OpenMode,
) -> Result<Vec<InputFile>, Box<dyn Error>> {
    let mut result = Vec::new();
    for path in expand_paths(pattern)? {
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let format = match extension.as_str() {
            "pds" => "pds",
            "ld" => "motec",
            "vbo" => "vbo",
            "mp4" => "aimd",
            // `.telemetry` (zstd MTJ), `.telemetry.jsonl[.zstd]`
            "telemetry" => "telemetry",
            "jsonl" | "zstd" | "zst" | "mtj" if is_jsonl_recording_path(&path) => "telemetry",
            _ => continue,
        };
        if required_format.is_some_and(|required| required != format) {
            continue;
        }
        let (created, modified) = file_timestamps(&path);
        if create_date_from.is_some_and(|from| created < from)
            || create_date_to.is_some_and(|to| created >= to)
        {
            continue;
        }
        #[cfg(not(target_os = "emscripten"))]
        let source: SourceRef = match format {
            "pds" => Arc::new(CosworthFile::open(&path)?),
            "motec" => Arc::new(MotecFile::open(&path)?),
            "vbo" => Arc::new(RacelogicFile::open(&path)?),
            "aimd" => Arc::new(AimFile::open(&path)?),
            "telemetry" if mode == OpenMode::ChannelDirectory => header_channel_source(&path)?,
            "telemetry" => open_telemetry_source(&path)?,
            _ => unreachable!(),
        };
        #[cfg(target_os = "emscripten")]
        let source: SourceRef = {
            let display = path.to_string_lossy().into_owned();
            let bytes = read_vfs(_bind, &display)?;
            match format {
                "pds" => Arc::new(CosworthFile::from_bytes(display, bytes)?) as SourceRef,
                "motec" => Arc::new(MotecFile::from_bytes(display, bytes)?) as SourceRef,
                "vbo" => Arc::new(RacelogicFile::from_bytes(display, bytes)?) as SourceRef,
                "aimd" => return Err("AiM MP4 is not supported in the WebAssembly build".into()),
                "telemetry" => {
                    return Err(".telemetry is not supported in the WebAssembly build".into())
                }
                _ => unreachable!(),
            }
        };
        result.push(InputFile {
            source,
            create_date_micros: created,
            modified_at_micros: modified,
        });
    }
    if result.is_empty() {
        return Err(
            format!("no telemetry files remained after format/date pruning for {pattern}").into(),
        );
    }
    Ok(result)
}

// ── telemetry_samples ───────────────────────────────────────────────

struct SamplesBind {
    files: Vec<InputFile>,
    channel_filter: HashSet<String>,
    start_ns: u64,
    end_ns: u64,
    /// Opt-in renaming / unit conversion. Empty means pass through untouched.
    map: ChannelMap,
}

#[derive(Clone, Copy)]
struct SampleSegment {
    file: usize,
    channel: usize,
    chunk: usize,
    local_start: u64,
    len: u64,
}

struct SamplesInit {
    next: AtomicUsize,
    segments: Vec<SampleSegment>,
    projected: Vec<u64>,
}

struct SamplesScan;

impl TelemetryTable for SamplesScan {
    type BindData = SamplesBind;
    type InitData = SamplesInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        let pattern = bind
            .get_parameter(0)?
            .get::<String>()?
            .ok_or("path must not be NULL")?;
        let files = open_paths(bind, &pattern, None, None, None)?;
        let filter_value = named_string(bind, "channel")?;
        let channel_filter = parse_channel_filter(filter_value.as_deref());
        if !channel_filter.is_empty() {
            let found = files
                .iter()
                .flat_map(|file| file.channels())
                .map(|channel| channel.name.to_ascii_lowercase())
                .collect::<HashSet<_>>();
            let missing = channel_filter
                .difference(&found)
                .cloned()
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                return Err(
                    format!("telemetry channel(s) not found: {}", missing.join(", ")).into(),
                );
            }
        }
        let start_ns = named_i64(bind, "start_ns")?.unwrap_or(0).max(0) as u64;
        let end_ns = named_i64(bind, "end_ns")?.unwrap_or(i64::MAX).max(0) as u64;
        if end_ns < start_ns {
            return Err("end_ns must be greater than or equal to start_ns".into());
        }

        let map = named_channel_map(bind)?;
        if !map.is_empty() {
            let available: Vec<String> = files
                .iter()
                .flat_map(|file| file.channels())
                .map(|channel| channel.name.clone())
                .collect();
            map.validate(&available)?;
        }

        bind.add_result_column("file", ty(LogicalTypeId::Varchar))?;
        bind.add_result_column("format", ty(LogicalTypeId::Varchar))?;
        bind.add_result_column("channel_id", ty(LogicalTypeId::UInteger))?;
        bind.add_result_column("channel", ty(LogicalTypeId::Varchar))?;
        bind.add_result_column("unit", ty(LogicalTypeId::Varchar))?;
        bind.add_result_column("unit_source", ty(LogicalTypeId::Varchar))?;
        bind.add_result_column("frequency_hz", ty(LogicalTypeId::Double))?;
        bind.add_result_column("sample_index", ty(LogicalTypeId::UBigint))?;
        bind.add_result_column("time_ns", ty(LogicalTypeId::Bigint))?;
        bind.add_result_column("value", ty(LogicalTypeId::Double))?;

        let cardinality = files
            .iter()
            .flat_map(|file| file.channels())
            .filter(|c| {
                channel_filter.is_empty() || channel_filter.contains(&c.name.to_ascii_lowercase())
            })
            .map(|c| c.sample_count)
            .sum();
        bind.set_cardinality(cardinality, start_ns == 0 && end_ns == i64::MAX as u64)?;
        Ok(SamplesBind {
            files,
            channel_filter,
            start_ns,
            end_ns,
            map,
        })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        let bind = init.get_bind_data::<SamplesBind>();
        let mut segments = Vec::new();
        for (file_idx, file) in bind.files.iter().enumerate() {
            for (channel_idx, channel) in file.channels().iter().enumerate() {
                if !bind.channel_filter.is_empty()
                    && !bind
                        .channel_filter
                        .contains(&channel.name.to_ascii_lowercase())
                {
                    continue;
                }
                for (chunk_idx, chunk) in channel.chunks.iter().enumerate() {
                    let period_ns = chunk.sample_period_ns;
                    let first = if bind.start_ns <= chunk.time_base_ns {
                        0
                    } else {
                        ceil_div(bind.start_ns - chunk.time_base_ns, period_ns)
                    }
                    .min(chunk.sample_count);
                    let past_end = if bind.end_ns <= chunk.time_base_ns {
                        0
                    } else {
                        ceil_div(bind.end_ns - chunk.time_base_ns, period_ns)
                    }
                    .min(chunk.sample_count);
                    let mut at = first;
                    while at < past_end {
                        let len = (past_end - at).min(VECTOR_SIZE);
                        segments.push(SampleSegment {
                            file: file_idx,
                            channel: channel_idx,
                            chunk: chunk_idx,
                            local_start: at,
                            len,
                        });
                        at += len;
                    }
                }
            }
        }
        init.set_max_threads(worker_count(segments.len()));
        Ok(SamplesInit {
            next: AtomicUsize::new(0),
            segments,
            projected: projected(init, SAMPLES_COLUMN_COUNT),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let state = func.get_init_data();
        let index = state.next.fetch_add(1, Ordering::Relaxed);
        let Some(segment) = state.segments.get(index) else {
            output.set_len(0)?;
            return Ok(());
        };
        let bind = func.get_bind_data();
        let file = &bind.files[segment.file];
        let channel = &file.channels()[segment.channel];
        let chunk = &channel.chunks[segment.chunk];
        let n = segment.len as usize;

        for (out_col, original) in state.projected.iter().copied().enumerate() {
            if out_col >= output.num_columns() {
                break;
            }
            match original {
                0 => {
                    let mut v = output.flat_vector(out_col)?;
                    for row in 0..n {
                        v.insert(row, file.path())?;
                    }
                }
                1 => {
                    let mut vector = output.flat_vector(out_col)?;
                    for row in 0..n {
                        vector.insert(row, file.format())?;
                    }
                }
                2 => output.flat_vector(out_col)?.typed_slice::<u32>()?[..n].fill(channel.id),
                3 => {
                    let mut vector = output.flat_vector(out_col)?;
                    let name = bind.map.name_for(&channel.name);
                    for row in 0..n {
                        vector.insert(row, name)?;
                    }
                }
                4 => {
                    let mut vector = output.flat_vector(out_col)?;
                    let (unit, _) =
                        bind.map
                            .unit_for(&channel.name, &channel.unit, channel.unit_source);
                    for row in 0..n {
                        vector.insert(row, unit.as_str())?;
                    }
                }
                5 => {
                    let mut vector = output.flat_vector(out_col)?;
                    let (_, source) =
                        bind.map
                            .unit_for(&channel.name, &channel.unit, channel.unit_source);
                    for row in 0..n {
                        vector.insert(row, source.name())?;
                    }
                }
                6 => output.flat_vector(out_col)?.typed_slice::<f64>()?[..n]
                    .fill(1e9 / chunk.sample_period_ns as f64),
                7 => {
                    let mut vector = output.flat_vector(out_col)?;
                    let dst = &mut vector.typed_slice::<u64>()?[..n];
                    for (row, value) in dst.iter_mut().enumerate() {
                        *value = chunk.sample_base + segment.local_start + row as u64;
                    }
                }
                8 => {
                    let mut vector = output.flat_vector(out_col)?;
                    let dst = &mut vector.typed_slice::<i64>()?[..n];
                    for (row, value) in dst.iter_mut().enumerate() {
                        *value = file.sample_time_ns(
                            segment.channel,
                            segment.chunk,
                            segment.local_start + row as u64,
                        ) as i64;
                    }
                }
                9 => {
                    let mut vector = output.flat_vector(out_col)?;
                    let rule = bind.map.rule_for(&channel.name);
                    let dst = &mut vector.typed_slice::<f64>()?[..n];
                    for (row, value) in dst.iter_mut().enumerate() {
                        let raw = file.decode(
                            segment.channel,
                            segment.chunk,
                            segment.local_start + row as u64,
                        );
                        // Only mapped channels are converted; everything else
                        // passes through byte-for-byte as decoded.
                        *value = match rule {
                            Some(rule) => rule.convert(raw),
                            None => raw,
                        };
                    }
                }
                _ => output.flat_vector(out_col)?.typed_slice::<i64>()?[..n].fill(index as i64),
            }
        }
        output.set_len(n)?;
        Ok(())
    }

    fn supports_pushdown() -> bool {
        true
    }
    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar)])
    }
    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![
            ("channel".into(), ty(LogicalTypeId::Varchar)),
            ("start_ns".into(), ty(LogicalTypeId::Bigint)),
            ("end_ns".into(), ty(LogicalTypeId::Bigint)),
            // Inline rules or a path to a rules file.
            ("channel_map".into(), ty(LogicalTypeId::Varchar)),
        ])
    }
}

// ── telemetry_metadata ──────────────────────────────────────────────

struct ChannelsBind {
    files: Vec<InputFile>,
    map: ChannelMap,
    rows: Vec<(usize, usize)>,
}
struct ChannelsInit {
    next: AtomicUsize,
    projected: Vec<u64>,
}
struct ChannelsScan;

impl TelemetryTable for ChannelsScan {
    type BindData = ChannelsBind;
    type InitData = ChannelsInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        let files = open_paths_with(
            bind,
            &bind
                .get_parameter(0)?
                .get::<String>()?
                .ok_or("path must not be NULL")?,
            None,
            None,
            None,
            OpenMode::ChannelDirectory,
        )?;
        let map = named_channel_map(bind)?;
        if !map.is_empty() {
            let available: Vec<String> = files
                .iter()
                .flat_map(|file| file.channels())
                .map(|channel| channel.name.clone())
                .collect();
            map.validate(&available)?;
        }
        for (name, logical) in [
            ("file", LogicalTypeId::Varchar),
            ("format", LogicalTypeId::Varchar),
            ("channel_id", LogicalTypeId::UInteger),
            ("name", LogicalTypeId::Varchar),
            ("unit", LogicalTypeId::Varchar),
            // Provenance of `unit`: declared / spec_default / unknown. Exposed
            // so queries can tell a unit the file stated from one implied by
            // the format spec, and skip channels with no unit at all.
            ("unit_source", LogicalTypeId::Varchar),
            ("canonical_unit", LogicalTypeId::Varchar),
            ("dimension", LogicalTypeId::Varchar),
            ("type_code", LogicalTypeId::UInteger),
            ("data_type", LogicalTypeId::Varchar),
            ("frequency_hz", LogicalTypeId::Double),
            ("sample_period_ns", LogicalTypeId::UBigint),
            ("sample_count", LogicalTypeId::UBigint),
            ("chunk_count", LogicalTypeId::UBigint),
            ("duration_ns", LogicalTypeId::UBigint),
        ] {
            bind.add_result_column(name, ty(logical))?;
        }
        let rows = files
            .iter()
            .enumerate()
            .flat_map(|(fi, file)| (0..file.channels().len()).map(move |ci| (fi, ci)))
            .collect::<Vec<_>>();
        bind.set_cardinality(rows.len() as u64, true)?;
        Ok(ChannelsBind { files, map, rows })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        let bind = init.get_bind_data::<ChannelsBind>();
        init.set_max_threads(worker_count(bind.rows.len()));
        Ok(ChannelsInit {
            next: AtomicUsize::new(0),
            projected: projected(init, CHANNELS_COLUMN_COUNT),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let state = func.get_init_data();
        let start = state
            .next
            .fetch_add(VECTOR_SIZE as usize, Ordering::Relaxed);
        let bind = func.get_bind_data();
        if start >= bind.rows.len() {
            output.set_len(0)?;
            return Ok(());
        }
        let end = (start + VECTOR_SIZE as usize).min(bind.rows.len());
        let n = end - start;
        for (out_col, original) in state.projected.iter().copied().enumerate() {
            if out_col >= output.num_columns() {
                break;
            }
            let mut vector = output.flat_vector(out_col)?;
            for (row, &(fi, ci)) in bind.rows[start..end].iter().enumerate() {
                let file = &bind.files[fi];
                let channel = &file.channels()[ci];
                match original {
                    0 => vector.insert(row, file.path())?,
                    1 => vector.insert(row, file.format())?,
                    2 => vector.typed_slice::<u32>()?[row] = channel.id,
                    3 => vector.insert(row, bind.map.name_for(&channel.name))?,
                    4 => {
                        let (unit, _) =
                            bind.map
                                .unit_for(&channel.name, &channel.unit, channel.unit_source);
                        vector.insert(row, unit.as_str())?
                    }
                    5 => {
                        let (_, source) =
                            bind.map
                                .unit_for(&channel.name, &channel.unit, channel.unit_source);
                        vector.insert(row, source.name())?
                    }
                    // Registry view of the unit: canonical spelling and physical
                    // dimension. NULL when the unit is absent or unrecognised,
                    // so an unknown unit reads as unknown rather than guessed.
                    6 => {
                        let (unit, _) =
                            bind.map
                                .unit_for(&channel.name, &channel.unit, channel.unit_source);
                        match motorsport_telemetry_core::units::normalize(&unit) {
                            Some(canonical) => vector.insert(row, canonical)?,
                            None => vector.set_null(row)?,
                        }
                    }
                    7 => {
                        let (unit, _) =
                            bind.map
                                .unit_for(&channel.name, &channel.unit, channel.unit_source);
                        match motorsport_telemetry_core::units::lookup(&unit) {
                            Some(def) => vector.insert(row, def.dimension.name())?,
                            None => vector.set_null(row)?,
                        }
                    }
                    8 => vector.typed_slice::<u32>()?[row] = channel.sample_type.code(),
                    9 => vector.insert(row, channel.sample_type.name())?,
                    10 => {
                        if let Some(value) = channel.frequency_hz() {
                            vector.typed_slice::<f64>()?[row] = value
                        } else {
                            vector.set_null(row)?
                        }
                    }
                    11 => {
                        if let Some(period) = channel.first_period_ns() {
                            vector.typed_slice::<u64>()?[row] = period
                        } else {
                            vector.set_null(row)?
                        }
                    }
                    12 => vector.typed_slice::<u64>()?[row] = channel.sample_count,
                    13 => vector.typed_slice::<u64>()?[row] = channel.chunks.len() as u64,
                    14 => vector.typed_slice::<u64>()?[row] = channel.duration_ns,
                    _ => vector.typed_slice::<i64>()?[row] = (start + row) as i64,
                }
            }
        }
        output.set_len(n)?;
        Ok(())
    }

    fn supports_pushdown() -> bool {
        true
    }
    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar)])
    }
    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![
            ("channel_map".into(), ty(LogicalTypeId::Varchar)),
            ("channels".into(), ty(LogicalTypeId::Varchar)),
        ])
    }
}

#[cfg(not(target_os = "emscripten"))]
fn fast_file_metadata(pattern: &str) -> Result<Vec<FileMetadata>, Box<dyn Error>> {
    expand_paths(pattern)?
        .into_iter()
        .map(|path| {
            match path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "pds" => cosworth_telemetry::read_metadata(&path).map_err(Into::into),
                "ld" => motec_telemetry::read_metadata(&path).map_err(Into::into),
                "vbo" => racelogic_telemetry::read_metadata(&path).map_err(Into::into),
                "mp4" => aim_telemetry::read_metadata(&path).map_err(Into::into),
                "telemetry" => telemetry_recording_metadata(&path),
                _ if is_jsonl_recording_path(&path) => telemetry_recording_metadata(&path),
                extension => Err(format!("unsupported telemetry extension {extension}").into()),
            }
        })
        .collect()
}

/// True for `.telemetry.jsonl`, `.jsonl`, `.mtj` and their `.zstd`/`.zst`
/// forms (MTJ recordings, not MTX sidecars).
#[cfg(not(target_os = "emscripten"))]
fn is_jsonl_recording_path(path: &Path) -> bool {
    telemetry_format::is_jsonl_path(path) && !telemetry_format::is_jsonl_ext_path(path)
}

#[cfg(target_os = "emscripten")]
fn is_jsonl_recording_path(_path: &Path) -> bool {
    false
}

/// Opens a `.telemetry` (zstd-compressed JSONL) or an MTJ
/// document as a shared source.
#[cfg(not(target_os = "emscripten"))]
fn open_telemetry_source(path: &Path) -> Result<SourceRef, Box<dyn Error>> {
    Ok(Arc::new(telemetry_format::JsonlRecording::open(path)?))
}

/// Summary of a `.telemetry` / MTJ recording with the stint model resolved,
/// in O(header): an MTJ document is decoded through its first two lines
/// only; older MTJ documents without summaries fall back to a full parse.
#[cfg(not(target_os = "emscripten"))]
fn telemetry_recording_metadata(path: &Path) -> Result<FileMetadata, Box<dyn Error>> {
    Ok(telemetry_format::read_metadata(path)?)
}

/// The channel directory of a `.telemetry` / MTJ recording as a source that
/// carries no samples, read from the header (`ch`) in O(header). Documents
/// written before the directory existed are parsed in full by the fallback
/// inside `telemetry_format::read_channels`.
#[cfg(not(target_os = "emscripten"))]
fn header_channel_source(path: &Path) -> Result<SourceRef, Box<dyn Error>> {
    let metadata = telemetry_format::read_metadata(path)?;
    let channels = telemetry_format::read_channels(path)?;
    let format = match metadata.format.as_str() {
        "aimd" => "aimd",
        "pds" => "pds",
        "motec" => "motec",
        "vbo" => "vbo",
        "telemetry" => "telemetry",
        _ => "jsonl",
    };
    Ok(Arc::new(HeaderSource {
        path: metadata.path,
        format,
        channels,
    }))
}

// ── telemetry_file_metadata: one fast summary row per file ─────────

struct FileMetadataBind {
    metadata: Vec<FileMetadata>,
}

struct FileMetadataInit {
    next: AtomicUsize,
    projected: Vec<u64>,
}

struct FileMetadataScan;

impl TelemetryTable for FileMetadataScan {
    type BindData = FileMetadataBind;
    type InitData = FileMetadataInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        #[cfg(not(target_os = "emscripten"))]
        let metadata = fast_file_metadata(
            &bind
                .get_parameter(0)?
                .get::<String>()?
                .ok_or("path must not be NULL")?,
        )?;
        #[cfg(target_os = "emscripten")]
        let metadata = open_paths(
            bind,
            &bind
                .get_parameter(0)?
                .get::<String>()?
                .ok_or("path must not be NULL")?,
            None,
            None,
            None,
        )?
        .iter()
        .map(|file| read_source_metadata(file.deref()))
        .collect::<Vec<_>>();
        for (name, logical) in [
            ("file", LogicalTypeId::Varchar),
            ("format", LogicalTypeId::Varchar),
            ("session_key", LogicalTypeId::Varchar),
            ("absolute_start_ns", LogicalTypeId::UBigint),
            ("absolute_end_ns", LogicalTypeId::UBigint),
            ("duration_ns", LogicalTypeId::UBigint),
            ("channel_count", LogicalTypeId::UBigint),
            ("sampled_channel_count", LogicalTypeId::UBigint),
            ("sample_count", LogicalTypeId::UBigint),
            ("schema_hash", LogicalTypeId::UBigint),
            ("driver_ids", LogicalTypeId::Varchar),
            ("lap_count", LogicalTypeId::UBigint),
            ("fastest_lap_number", LogicalTypeId::Bigint),
            ("fastest_lap_time_ns", LogicalTypeId::UBigint),
            ("video_frame_count", LogicalTypeId::UBigint),
            ("driver", LogicalTypeId::Varchar),
            ("vehicle", LogicalTypeId::Varchar),
            ("venue", LogicalTypeId::Varchar),
            ("event", LogicalTypeId::Varchar),
            ("session", LogicalTypeId::Varchar),
            ("date", LogicalTypeId::Varchar),
            ("time", LogicalTypeId::Varchar),
            ("absolute_clock", LogicalTypeId::Varchar),
            ("flying_lap_count", LogicalTypeId::UBigint),
            ("stint_count", LogicalTypeId::UBigint),
            ("fastest_lap_label", LogicalTypeId::Varchar),
            ("source_format", LogicalTypeId::Varchar),
        ] {
            bind.add_result_column(name, ty(logical))?;
        }
        bind.set_cardinality(metadata.len() as u64, true)?;
        Ok(FileMetadataBind { metadata })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        let bind = init.get_bind_data::<FileMetadataBind>();
        init.set_max_threads(worker_count(bind.metadata.len()));
        Ok(FileMetadataInit {
            next: AtomicUsize::new(0),
            projected: projected(init, 27),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let state = func.get_init_data();
        let start = state
            .next
            .fetch_add(VECTOR_SIZE as usize, Ordering::Relaxed);
        let bind = func.get_bind_data();
        if start >= bind.metadata.len() {
            output.set_len(0)?;
            return Ok(());
        }
        let end = (start + VECTOR_SIZE as usize).min(bind.metadata.len());
        let n = end - start;
        for (out_col, original) in state.projected.iter().copied().enumerate() {
            if out_col >= output.num_columns() {
                break;
            }
            let mut vector = output.flat_vector(out_col)?;
            for (row, metadata) in bind.metadata[start..end].iter().enumerate() {
                match original {
                    0 => vector.insert(row, metadata.path.as_str())?,
                    1 => vector.insert(row, metadata.format.as_str())?,
                    2 => match &metadata.session_key {
                        Some(value) => vector.insert(row, value.as_str())?,
                        None => vector.set_null(row)?,
                    },
                    3 => match metadata.absolute_start_ns {
                        Some(value) => vector.typed_slice::<u64>()?[row] = value,
                        None => vector.set_null(row)?,
                    },
                    4 => match metadata.absolute_end_ns {
                        Some(value) => vector.typed_slice::<u64>()?[row] = value,
                        None => vector.set_null(row)?,
                    },
                    5 => vector.typed_slice::<u64>()?[row] = metadata.duration_ns,
                    6 => vector.typed_slice::<u64>()?[row] = metadata.channel_count as u64,
                    7 => vector.typed_slice::<u64>()?[row] = metadata.sampled_channel_count as u64,
                    8 => vector.typed_slice::<u64>()?[row] = metadata.sample_count,
                    9 => vector.typed_slice::<u64>()?[row] = metadata.schema_hash,
                    10 => {
                        let value = metadata
                            .driver_ids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",");
                        vector.insert(row, value.as_str())?
                    }
                    11 => vector.typed_slice::<u64>()?[row] = metadata.laps.len() as u64,
                    12 => match &metadata.fastest_lap {
                        Some(lap) => vector.typed_slice::<i64>()?[row] = lap.number,
                        None => vector.set_null(row)?,
                    },
                    13 => match &metadata.fastest_lap {
                        Some(lap) => vector.typed_slice::<u64>()?[row] = lap.duration_ns,
                        None => vector.set_null(row)?,
                    },
                    14 => match metadata.video_frame_count {
                        Some(value) => vector.typed_slice::<u64>()?[row] = value,
                        None => vector.set_null(row)?,
                    },
                    15 => vector.insert(row, metadata.identity.driver.as_str())?,
                    16 => vector.insert(row, metadata.identity.vehicle.as_str())?,
                    17 => vector.insert(row, metadata.identity.venue.as_str())?,
                    18 => vector.insert(row, metadata.identity.event.as_str())?,
                    19 => vector.insert(row, metadata.identity.session.as_str())?,
                    20 => vector.insert(row, metadata.identity.date.as_str())?,
                    21 => vector.insert(row, metadata.identity.time.as_str())?,
                    22 => match &metadata.absolute_clock {
                        Some(value) => vector.insert(row, value.as_str())?,
                        None => vector.set_null(row)?,
                    },
                    23 => {
                        vector.typed_slice::<u64>()?[row] = metadata
                            .laps
                            .iter()
                            .filter(|lap| lap.kind.is_flying())
                            .count()
                            as u64
                    }
                    24 => {
                        vector.typed_slice::<u64>()?[row] =
                            u64::from(metadata.laps.iter().map(|lap| lap.stint).max().unwrap_or(0))
                    }
                    25 => match &metadata.fastest_lap {
                        Some(lap) => vector.insert(row, lap.label().as_str())?,
                        None => vector.set_null(row)?,
                    },
                    26 => vector.insert(row, metadata.source_format.as_str())?,
                    _ => unreachable!(),
                }
            }
        }
        output.set_len(n)?;
        Ok(())
    }

    fn supports_pushdown() -> bool {
        true
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar)])
    }
}

// ── telemetry_laps: one classified lap per row ─────────────────────

struct LapsBind {
    rows: Vec<(String, String, motorsport_telemetry_core::LapMetadata)>,
}

struct LapsInit {
    next: AtomicUsize,
    projected: Vec<u64>,
}

struct LapsScan;

impl TelemetryTable for LapsScan {
    type BindData = LapsBind;
    type InitData = LapsInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        #[cfg(not(target_os = "emscripten"))]
        let metadata = fast_file_metadata(
            &bind
                .get_parameter(0)?
                .get::<String>()?
                .ok_or("path must not be NULL")?,
        )?;
        #[cfg(target_os = "emscripten")]
        let metadata = open_paths(
            bind,
            &bind
                .get_parameter(0)?
                .get::<String>()?
                .ok_or("path must not be NULL")?,
            None,
            None,
            None,
        )?
        .iter()
        .map(|file| read_source_metadata(file.deref()))
        .collect::<Vec<_>>();
        let rows = metadata
            .into_iter()
            .flat_map(|file| {
                let path = file.path.clone();
                let format = file.format.clone();
                file.laps
                    .into_iter()
                    .map(move |lap| (path.clone(), format.clone(), lap))
            })
            .collect::<Vec<_>>();
        for (name, logical) in [
            ("file", LogicalTypeId::Varchar),
            ("format", LogicalTypeId::Varchar),
            ("lap_number", LogicalTypeId::Bigint),
            ("stint", LogicalTypeId::UInteger),
            ("stint_lap", LogicalTypeId::Bigint),
            ("kind", LogicalTypeId::Varchar),
            ("label", LogicalTypeId::Varchar),
            ("flying", LogicalTypeId::Boolean),
            ("complete", LogicalTypeId::Boolean),
            ("start_ns", LogicalTypeId::UBigint),
            ("end_ns", LogicalTypeId::UBigint),
            ("duration_ns", LogicalTypeId::UBigint),
            ("first_video_frame", LogicalTypeId::UBigint),
        ] {
            bind.add_result_column(name, ty(logical))?;
        }
        bind.set_cardinality(rows.len() as u64, true)?;
        Ok(LapsBind { rows })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        let bind = init.get_bind_data::<LapsBind>();
        init.set_max_threads(worker_count(bind.rows.len()));
        Ok(LapsInit {
            next: AtomicUsize::new(0),
            projected: projected(init, 13),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let state = func.get_init_data();
        let start = state
            .next
            .fetch_add(VECTOR_SIZE as usize, Ordering::Relaxed);
        let bind = func.get_bind_data();
        if start >= bind.rows.len() {
            output.set_len(0)?;
            return Ok(());
        }
        let end = (start + VECTOR_SIZE as usize).min(bind.rows.len());
        let n = end - start;
        for (out_col, original) in state.projected.iter().copied().enumerate() {
            if out_col >= output.num_columns() {
                break;
            }
            let mut vector = output.flat_vector(out_col)?;
            for (row, (path, format, lap)) in bind.rows[start..end].iter().enumerate() {
                match original {
                    0 => vector.insert(row, path.as_str())?,
                    1 => vector.insert(row, format.as_str())?,
                    2 => vector.typed_slice::<i64>()?[row] = lap.number,
                    3 => vector.typed_slice::<u32>()?[row] = lap.stint,
                    4 => vector.typed_slice::<i64>()?[row] = lap.stint_lap,
                    5 => vector.insert(row, lap.kind.as_str())?,
                    6 => vector.insert(row, lap.label().as_str())?,
                    7 => vector.typed_slice::<bool>()?[row] = lap.kind.is_flying(),
                    8 => vector.typed_slice::<bool>()?[row] = lap.complete,
                    9 => vector.typed_slice::<u64>()?[row] = lap.start_ns,
                    10 => vector.typed_slice::<u64>()?[row] = lap.end_ns,
                    11 => vector.typed_slice::<u64>()?[row] = lap.duration_ns,
                    12 => match lap.first_video_frame {
                        Some(frame) => vector.typed_slice::<u64>()?[row] = frame,
                        None => vector.set_null(row)?,
                    },
                    _ => unreachable!(),
                }
            }
        }
        output.set_len(n)?;
        Ok(())
    }

    fn supports_pushdown() -> bool {
        true
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar)])
    }
}

// ── read_telemetry_normalized: the blessed channels, one row per instant ──

// Driver IDs are discrete signals. Resolve metadata once per input file, after
// session ordering, so a shared ID can mean different drivers in different files.
struct DriverContext {
    channel: Option<usize>,
    metadata: telemetry::MetadataMap,
}

impl DriverContext {
    fn load(file: &InputFile) -> Result<Self, Box<dyn Error>> {
        let mut metadata = file.extra_metadata();
        telemetry::load_track_metadata(file.path(), &telemetry::OpenOptions::default())?
            .apply_to(&mut metadata);
        Ok(Self {
            channel: matching_channel(file.deref(), &["driverid", "driver", "driverindex"]),
            metadata,
        })
    }

    fn write_column(
        &self,
        file: &InputFile,
        column: &str,
        output: &mut DataChunkHandle,
        out_col: usize,
        times: impl Iterator<Item = u64>,
    ) -> Result<(), Box<dyn Error>> {
        let mut vector = output.flat_vector(out_col)?;
        let mut previous = None;
        let mut text = None;
        for (row, time) in times.enumerate() {
            let id = self
                .channel
                .and_then(|i| file.sample_at(i, time, false))
                .filter(|v| v.is_finite());
            if column == "driver_id" {
                match id {
                    Some(value) => vector.typed_slice::<i64>()?[row] = value.round() as i64,
                    None => vector.set_null(row)?,
                }
                continue;
            }
            // Cache the current stint, preserving fractional IDs for the lookup.
            if row == 0 || id != previous {
                previous = id;
                text = match column {
                    "driver_name" => {
                        id.and_then(|v| telemetry::driver_name_for_id(&self.metadata, v))
                    }
                    "driver_license" => Some(telemetry::driver_license_for_id(
                        &self.metadata,
                        id.unwrap_or_default(),
                    )),
                    _ => unreachable!(),
                };
            }
            match text {
                Some(value) => vector.insert(row, value)?,
                None => vector.set_null(row)?,
            }
        }
        Ok(())
    }
}

/// Column order of `read_telemetry_normalized` after `time_ns` and the
/// optional `filename`. Adds driver context to `telemetry::NormalizedSample`.
#[cfg(not(target_os = "emscripten"))]
const NORMALIZED_COLUMNS: &[(&str, LogicalTypeId)] = &[
    ("speed_mps", LogicalTypeId::Double),
    ("throttle_fraction", LogicalTypeId::Double),
    ("brake_fraction", LogicalTypeId::Double),
    ("brake_pressure_bar", LogicalTypeId::Double),
    ("clutch_fraction", LogicalTypeId::Double),
    ("steering_deg", LogicalTypeId::Double),
    ("gear", LogicalTypeId::Bigint),
    ("rpm", LogicalTypeId::Double),
    ("lap_number", LogicalTypeId::Bigint),
    ("stint", LogicalTypeId::UInteger),
    ("stint_lap_number", LogicalTypeId::Bigint),
    ("lap_kind", LogicalTypeId::Varchar),
    ("lap_label", LogicalTypeId::Varchar),
    ("lap_progress", LogicalTypeId::Double),
    ("lap_time_s", LogicalTypeId::Double),
    ("latitude_deg", LogicalTypeId::Double),
    ("longitude_deg", LogicalTypeId::Double),
    ("time_of_day_ns", LogicalTypeId::UBigint),
    ("absolute_time_ns", LogicalTypeId::UBigint),
    ("driver_id", LogicalTypeId::Bigint),
    ("driver_name", LogicalTypeId::Varchar),
    ("driver_license", LogicalTypeId::Varchar),
];

#[cfg(not(target_os = "emscripten"))]
struct NormalizedBind {
    drivers: Vec<DriverContext>,
    files: Vec<InputFile>,
    ranges: Vec<(u64, u64, u64)>, // start_ns, end_ns, row_count
    rate: u64,
    include_filename: bool,
}

#[cfg(not(target_os = "emscripten"))]
struct NormalizedInit {
    next: AtomicUsize,
    segments: Vec<WideSegment>,
    projected: Vec<u64>,
    /// One normalizer per file, built by whichever worker touches the file
    /// first and shared afterwards, so roles, track match, laps, clock and
    /// unit inference are resolved once per file rather than once per chunk.
    normalizers: Vec<std::sync::OnceLock<telemetry::TelemetryNormalizer<'static>>>,
}

#[cfg(not(target_os = "emscripten"))]
struct NormalizedScan;

#[cfg(not(target_os = "emscripten"))]
impl TelemetryTable for NormalizedScan {
    type BindData = NormalizedBind;
    type InitData = NormalizedInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        let pattern = bind
            .get_parameter(0)?
            .get::<String>()?
            .ok_or("path must not be NULL")?;
        let create_date_from = named_timestamp(bind, "create_date_from")?;
        let create_date_to = named_timestamp(bind, "create_date_to")?;
        let files = open_paths(bind, &pattern, None, create_date_from, create_date_to)?;
        let rate = named_i64(bind, "rate")?.unwrap_or(100);
        if !(1..=5000).contains(&rate) {
            return Err("rate must be between 1 and 5000 Hz".into());
        }
        let rate = rate as u64;
        let start_ns = named_i64(bind, "start_ns")?.unwrap_or(0).max(0) as u64;
        let requested_end = named_i64(bind, "end_ns")?.unwrap_or(i64::MAX).max(0) as u64;
        if requested_end < start_ns {
            return Err("end_ns must be greater than or equal to start_ns".into());
        }
        let include_filename = named_bool(bind, "filename")?.unwrap_or(false)
            || named_bool(bind, "add_filename_as_column")?.unwrap_or(false);
        let ranges = files
            .iter()
            .map(|file| {
                let duration_ns = file
                    .channels()
                    .iter()
                    .map(|channel| channel.duration_ns)
                    .max()
                    .unwrap_or(0);
                let end_ns = requested_end.min(duration_ns);
                let rows = if end_ns > start_ns {
                    ((u128::from(end_ns - start_ns) * u128::from(rate)).div_ceil(1_000_000_000))
                        as u64
                } else {
                    0
                };
                (start_ns, end_ns, rows)
            })
            .collect::<Vec<_>>();
        bind.add_result_column("time_ns", ty(LogicalTypeId::Bigint))?;
        if include_filename {
            bind.add_result_column("filename", ty(LogicalTypeId::Varchar))?;
        }
        for (name, logical) in NORMALIZED_COLUMNS {
            bind.add_result_column(name, ty(logical.clone()))?;
        }
        bind.set_cardinality(ranges.iter().map(|range| range.2).sum(), true)?;
        Ok(NormalizedBind {
            drivers: files
                .iter()
                .map(DriverContext::load)
                .collect::<Result<_, _>>()?,
            files,
            ranges,
            rate,
            include_filename,
        })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        let bind = init.get_bind_data::<NormalizedBind>();
        let mut segments = Vec::new();
        for (file, &(_, _, rows)) in bind.ranges.iter().enumerate() {
            let mut row = 0;
            while row < rows {
                let len = (rows - row).min(VECTOR_SIZE);
                segments.push(WideSegment {
                    file,
                    row_start: row,
                    len,
                });
                row += len;
            }
        }
        init.set_max_threads(worker_count(segments.len()));
        let fixed = 1 + usize::from(bind.include_filename);
        Ok(NormalizedInit {
            next: AtomicUsize::new(0),
            segments,
            projected: projected(init, (fixed + NORMALIZED_COLUMNS.len()) as u64),
            normalizers: (0..bind.files.len())
                .map(|_| std::sync::OnceLock::new())
                .collect(),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        use telemetry::SourceExt;
        let state = func.get_init_data();
        let segment_idx = state.next.fetch_add(1, Ordering::Relaxed);
        let Some(segment) = state.segments.get(segment_idx) else {
            output.set_len(0)?;
            return Ok(());
        };
        let bind = func.get_bind_data();
        let file = &bind.files[segment.file];
        let start_ns = bind.ranges[segment.file].0;
        let n = segment.len as usize;
        let time_at = |row: usize| -> u64 {
            let source_row = segment.row_start + row as u64;
            (u128::from(start_ns)
                + u128::from(source_row) * 1_000_000_000u128 / u128::from(bind.rate))
                as u64
        };
        // Driver-only projections need no normalized samples or lap reconstruction.
        let samples = std::cell::LazyCell::new(|| {
            let normalizer = state.normalizers[segment.file].get_or_init(|| {
                // SAFETY: the source lives in an `Arc` inside the bind data, which
                // DuckDB keeps alive for as long as this init data exists; the
                // heap allocation behind the `Arc` never moves. The normalizer is
                // dropped with the init data, so the `'static` it claims is never
                // observed past the bind data's lifetime.
                let source: &'static dyn TelemetrySource = unsafe { &*Arc::as_ptr(&file.source) };
                telemetry::TelemetryNormalizer::new(source, source.signal_roles())
            });
            (0..n)
                .map(|row| normalizer.sample(time_at(row)))
                .collect::<Vec<_>>()
        });
        let fixed = 1 + usize::from(bind.include_filename);
        for (out_col, original) in state.projected.iter().copied().enumerate() {
            if out_col >= output.num_columns() {
                break;
            }
            let original = original as usize;
            if original >= fixed {
                let column = NORMALIZED_COLUMNS[original - fixed].0;
                if matches!(column, "driver_id" | "driver_name" | "driver_license") {
                    bind.drivers[segment.file].write_column(
                        file,
                        column,
                        output,
                        out_col,
                        (0..n).map(time_at),
                    )?;
                    continue;
                }
            }
            let mut vector = output.flat_vector(out_col)?;
            if original == 0 {
                let dst = &mut vector.typed_slice::<i64>()?[..n];
                for (row, value) in dst.iter_mut().enumerate() {
                    *value = time_at(row) as i64;
                }
                continue;
            }
            if bind.include_filename && original == 1 {
                for row in 0..n {
                    vector.insert(row, file.path())?;
                }
                continue;
            }
            let column = original - fixed;
            macro_rules! f64_col {
                ($field:ident) => {{
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.$field {
                            Some(value) => vector.typed_slice::<f64>()?[row] = value,
                            None => vector.set_null(row)?,
                        }
                    }
                }};
            }
            match NORMALIZED_COLUMNS[column].0 {
                "speed_mps" => f64_col!(speed_mps),
                "throttle_fraction" => f64_col!(throttle_fraction),
                "brake_fraction" => f64_col!(brake_fraction),
                "brake_pressure_bar" => f64_col!(brake_pressure_bar),
                "clutch_fraction" => f64_col!(clutch_fraction),
                "steering_deg" => f64_col!(steering_deg),
                "rpm" => f64_col!(rpm),
                "lap_progress" => f64_col!(lap_progress),
                "lap_time_s" => f64_col!(lap_time_s),
                "latitude_deg" => f64_col!(latitude_deg),
                "longitude_deg" => f64_col!(longitude_deg),
                "gear" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.gear {
                            Some(value) => vector.typed_slice::<i64>()?[row] = value,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                "lap_number" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.lap_number {
                            Some(value) => vector.typed_slice::<i64>()?[row] = value,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                "stint_lap_number" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.stint_lap_number {
                            Some(value) => vector.typed_slice::<i64>()?[row] = value,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                "stint" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.stint {
                            Some(value) => vector.typed_slice::<u32>()?[row] = value,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                "lap_kind" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.lap_kind {
                            Some(kind) => vector.insert(row, kind.as_str())?,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                "lap_label" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match &sample.lap_label {
                            Some(label) => vector.insert(row, label.as_str())?,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                "time_of_day_ns" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.time_of_day_ns {
                            Some(value) => vector.typed_slice::<u64>()?[row] = value,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                "absolute_time_ns" => {
                    for (row, sample) in samples.iter().enumerate() {
                        match sample.absolute_time_ns {
                            Some(value) => vector.typed_slice::<u64>()?[row] = value,
                            None => vector.set_null(row)?,
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        output.set_len(n)?;
        Ok(())
    }

    fn supports_pushdown() -> bool {
        true
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar)])
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![
            ("rate".into(), ty(LogicalTypeId::Bigint)),
            ("start_ns".into(), ty(LogicalTypeId::Bigint)),
            ("end_ns".into(), ty(LogicalTypeId::Bigint)),
            ("filename".into(), ty(LogicalTypeId::Boolean)),
            ("add_filename_as_column".into(), ty(LogicalTypeId::Boolean)),
            ("create_date_from".into(), ty(LogicalTypeId::Timestamp)),
            ("create_date_to".into(), ty(LogicalTypeId::Timestamp)),
        ])
    }
}

// ── telemetry_session_metadata: grouped multi-file summaries ───────

struct SessionMetadataBind {
    sessions: Vec<motorsport_telemetry_core::SessionMetadata>,
    files: Vec<FileMetadata>,
}

struct SessionMetadataInit {
    next: AtomicUsize,
    projected: Vec<u64>,
}

struct SessionMetadataScan;

impl TelemetryTable for SessionMetadataScan {
    type BindData = SessionMetadataBind;
    type InitData = SessionMetadataInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        #[cfg(not(target_os = "emscripten"))]
        let files = fast_file_metadata(
            &bind
                .get_parameter(0)?
                .get::<String>()?
                .ok_or("path must not be NULL")?,
        )?;
        #[cfg(target_os = "emscripten")]
        let files = open_paths(
            bind,
            &bind
                .get_parameter(0)?
                .get::<String>()?
                .ok_or("path must not be NULL")?,
            None,
            None,
            None,
        )?
        .iter()
        .map(|file| read_source_metadata(file.deref()))
        .collect::<Vec<_>>();
        let max_gap_seconds = named_i64(bind, "max_gap_seconds")?.unwrap_or(60);
        if !(0..=86_400).contains(&max_gap_seconds) {
            return Err("max_gap_seconds must be between 0 and 86400".into());
        }
        let sessions = group_sessions(&files, max_gap_seconds as u64 * 1_000_000_000);
        for (name, logical) in [
            ("session_key", LogicalTypeId::Varchar),
            ("file_count", LogicalTypeId::UBigint),
            ("absolute_start_ns", LogicalTypeId::UBigint),
            ("absolute_end_ns", LogicalTypeId::UBigint),
            ("duration_ns", LogicalTypeId::UBigint),
            ("driver_ids", LogicalTypeId::Varchar),
            ("stint_count", LogicalTypeId::UBigint),
            ("lap_count", LogicalTypeId::UBigint),
            ("fastest_lap_number", LogicalTypeId::Bigint),
            ("fastest_lap_time_ns", LogicalTypeId::UBigint),
        ] {
            bind.add_result_column(name, ty(logical))?;
        }
        bind.set_cardinality(sessions.len() as u64, true)?;
        Ok(SessionMetadataBind { sessions, files })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        Ok(SessionMetadataInit {
            next: AtomicUsize::new(0),
            projected: projected(init, 10),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let state = func.get_init_data();
        let start = state
            .next
            .fetch_add(VECTOR_SIZE as usize, Ordering::Relaxed);
        let bind = func.get_bind_data();
        if start >= bind.sessions.len() {
            output.set_len(0)?;
            return Ok(());
        }
        let end = (start + VECTOR_SIZE as usize).min(bind.sessions.len());
        let n = end - start;
        for (out_col, original) in state.projected.iter().copied().enumerate() {
            if out_col >= output.num_columns() {
                break;
            }
            let mut vector = output.flat_vector(out_col)?;
            for (row, session) in bind.sessions[start..end].iter().enumerate() {
                match original {
                    0 => vector.insert(row, session.session_key.as_str())?,
                    1 => vector.typed_slice::<u64>()?[row] = session.files.len() as u64,
                    2 => match session.absolute_start_ns {
                        Some(value) => vector.typed_slice::<u64>()?[row] = value,
                        None => vector.set_null(row)?,
                    },
                    3 => match session.absolute_end_ns {
                        Some(value) => vector.typed_slice::<u64>()?[row] = value,
                        None => vector.set_null(row)?,
                    },
                    4 => vector.typed_slice::<u64>()?[row] = session.duration_ns,
                    5 => {
                        let value = session
                            .files
                            .iter()
                            .flat_map(|index| bind.files[*index].driver_ids.iter().copied())
                            .collect::<std::collections::BTreeSet<_>>()
                            .into_iter()
                            .map(|driver| driver.to_string())
                            .collect::<Vec<_>>()
                            .join(",");
                        vector.insert(row, value.as_str())?
                    }
                    6 => vector.typed_slice::<u64>()?[row] = session.driver_stints.len() as u64,
                    7 => vector.typed_slice::<u64>()?[row] = session.laps.len() as u64,
                    8 => match &session.fastest_lap {
                        Some(lap) => vector.typed_slice::<i64>()?[row] = lap.number,
                        None => vector.set_null(row)?,
                    },
                    9 => match &session.fastest_lap {
                        Some(lap) => vector.typed_slice::<u64>()?[row] = lap.duration_ns,
                        None => vector.set_null(row)?,
                    },
                    _ => unreachable!(),
                }
            }
        }
        output.set_len(n)?;
        Ok(())
    }

    fn supports_pushdown() -> bool {
        true
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar)])
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![("max_gap_seconds".into(), ty(LogicalTypeId::Bigint))])
    }
}

// ── read_telemetry: projected, resampled wide relation ─────────────

struct WideBind {
    files: Vec<InputFile>,
    names: Vec<String>,
    // [file][wide channel column] -> source channel index
    source_channels: Vec<Vec<Option<usize>>>,
    ranges: Vec<(u64, u64, u64)>, // start_ns, end_ns, row_count
    rate: u64,
    linear: bool,
    include_filename: bool,
    include_create_date: bool,
    include_modified_at: bool,
    /// Opt-in renaming / unit conversion applied to the wide columns.
    /// Retained so `telemetry_column_comments` and the bind-time column names
    /// agree on what each column is called.
    #[allow(dead_code)]
    map: ChannelMap,
    /// Per wide column, the (scale, offset) to apply. None = pass through.
    conversions: Vec<Option<(f64, f64)>>,
    session_mode: bool,
    session_key: String,
    session_offsets_ns: Vec<i128>,
    drivers: Vec<DriverContext>,
    lap_channels: Vec<Option<usize>>,
}

#[derive(Clone, Copy)]
struct WideSegment {
    file: usize,
    row_start: u64,
    len: u64,
}
struct WideInit {
    next: AtomicUsize,
    segments: Vec<WideSegment>,
    projected: Vec<u64>,
}
struct WideScan;

impl TelemetryTable for WideScan {
    type BindData = WideBind;
    type InitData = WideInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        let config = bind.reader_config()?;
        let pattern = bind
            .get_parameter(0)?
            .get::<String>()?
            .ok_or("path must not be NULL")?;
        let create_date_from = named_timestamp(bind, "create_date_from")?;
        let create_date_to = named_timestamp(bind, "create_date_to")?;
        if matches!((create_date_from, create_date_to), (Some(from), Some(to)) if to < from) {
            return Err("create_date_to must be greater than or equal to create_date_from".into());
        }
        let mut files = open_paths(
            bind,
            &pattern,
            config.format,
            create_date_from,
            create_date_to,
        )?;
        let mut metadata = files
            .iter()
            .map(|file| read_source_metadata(file.deref()))
            .collect::<Vec<_>>();
        let mut session_key = String::new();
        let mut session_base_ns = 0u64;
        if config.session {
            let max_gap_seconds = named_i64(bind, "max_gap_seconds")?.unwrap_or(60);
            if !(0..=86_400).contains(&max_gap_seconds) {
                return Err("max_gap_seconds must be between 0 and 86400".into());
            }
            let sessions = group_sessions(&metadata, max_gap_seconds as u64 * 1_000_000_000);
            if sessions.len() != 1 {
                return Err(format!(
                    "read_telemetry_session matched {} sessions; narrow the glob or adjust max_gap_seconds",
                    sessions.len()
                )
                .into());
            }
            let session = &sessions[0];
            session_key = session.session_key.clone();
            session_base_ns = session.absolute_start_ns.unwrap_or(0);
            files = session
                .files
                .iter()
                .map(|index| files[*index].clone())
                .collect();
            metadata = session
                .files
                .iter()
                .map(|index| metadata[*index].clone())
                .collect();
        }
        let rate = named_i64(bind, "rate")?.unwrap_or(100);
        if !(1..=5000).contains(&rate) {
            return Err("rate must be between 1 and 5000 Hz".into());
        }
        let start_ns = named_i64(bind, "start_ns")?.unwrap_or(0).max(0) as u64;
        let requested_end = named_i64(bind, "end_ns")?.unwrap_or(i64::MAX).max(0) as u64;
        if requested_end < start_ns {
            return Err("end_ns must be greater than or equal to start_ns".into());
        }
        let interpolation = named_string(bind, "interpolate")?
            .unwrap_or_else(|| "linear".into())
            .to_ascii_lowercase();
        if interpolation != "previous" && interpolation != "linear" {
            return Err("interpolate must be 'previous' or 'linear'".into());
        }
        let filter = parse_channel_filter(named_string(bind, "channels")?.as_deref());
        // `filename` follows DuckDB's read_json/read_csv convention. Keep the
        // more explicit spelling as an alias for callers that use it already.
        let include_filename = named_bool(bind, "filename")?.unwrap_or(false)
            || named_bool(bind, "add_filename_as_column")?.unwrap_or(false);
        let include_timestamps = named_bool(bind, "timestamps")?.unwrap_or(false);
        // Unit aliases are strict DuckDB logical types, so opt in: they make
        // provenance available to telemetry_convert_column but intentionally
        // require an explicit ::DOUBLE before generic numeric functions.
        let tag_units = named_bool(bind, "unit_tags")?.unwrap_or(false);
        let include_create_date =
            include_timestamps || named_bool(bind, "add_create_date_as_column")?.unwrap_or(false);
        let include_modified_at =
            include_timestamps || named_bool(bind, "add_modified_at_as_column")?.unwrap_or(false);

        let mut names = Vec::new();
        let mut keys = HashSet::new();
        for file in &files {
            for channel in file.channels() {
                let key = channel.name.to_ascii_lowercase();
                if channel.sample_count == 0
                    || (!filter.is_empty() && !filter.contains(&key))
                    || !keys.insert(key)
                {
                    continue;
                }
                names.push(channel.name.clone());
            }
        }
        if !filter.is_empty() {
            let found = names
                .iter()
                .map(|n| n.to_ascii_lowercase())
                .collect::<HashSet<_>>();
            let missing = filter.difference(&found).cloned().collect::<Vec<_>>();
            if !missing.is_empty() {
                return Err(
                    format!("telemetry channel(s) not found: {}", missing.join(", ")).into(),
                );
            }
        }

        // Opt-in renaming / unit conversion. Parsed before columns are
        // declared because a rename changes the SQL column name itself.
        let channel_map = named_channel_map(bind)?;
        if !channel_map.is_empty() {
            let available: Vec<String> = files
                .iter()
                .flat_map(|file| file.channels())
                .map(|channel| channel.name.clone())
                .collect();
            channel_map.validate(&available)?;
        }
        // Precompute per-column conversions so the hot loop stays a multiply.
        let conversions: Vec<Option<(f64, f64)>> = names
            .iter()
            .map(|name| {
                channel_map
                    .rule_for(name)
                    .filter(|rule| !rule.is_identity())
                    .map(|rule| (rule.scale, rule.offset))
            })
            .collect();

        if config.session {
            for (name, logical) in [
                ("session_key", LogicalTypeId::Varchar),
                ("time_ns", LogicalTypeId::Bigint),
                ("file_time_ns", LogicalTypeId::Bigint),
                ("source_file", LogicalTypeId::Varchar),
                ("video_file_index", LogicalTypeId::UInteger),
                ("video_frame_index", LogicalTypeId::UBigint),
                ("video_sync_time", LogicalTypeId::Double),
                ("driver_id", LogicalTypeId::Bigint),
                ("lap_number", LogicalTypeId::Bigint),
                ("driver_name", LogicalTypeId::Varchar),
                ("driver_license", LogicalTypeId::Varchar),
            ] {
                bind.add_result_column(name, ty(logical))?;
            }
        } else {
            if include_filename {
                bind.add_result_column("filename", ty(LogicalTypeId::Varchar))?;
            }
            if include_create_date {
                bind.add_result_column("create_date", ty(LogicalTypeId::Timestamp))?;
            }
            if include_modified_at {
                bind.add_result_column("modified_at", ty(LogicalTypeId::Timestamp))?;
            }
            bind.add_result_column("time_ns", ty(LogicalTypeId::Bigint))?;
        }
        // Wide telemetry columns remain physically DOUBLE, but known units are
        // carried as logical aliases. telemetry_convert_column() reads this
        // tag, while ordinary DuckDB arithmetic continues to work normally.
        for name in &names {
            let declared_units = files
                .iter()
                .flat_map(|file| file.channels())
                .filter(|channel| channel.name.eq_ignore_ascii_case(name))
                .map(|channel| {
                    channel_map
                        .unit_for(&channel.name, &channel.unit, channel.unit_source)
                        .0
                })
                .collect::<HashSet<_>>();
            let logical = if tag_units && declared_units.len() == 1 {
                unit_sql::tagged_double(declared_units.iter().next().unwrap())
            } else {
                // A mixed-file query with conflicting units has no truthful
                // single tag. Leave it untagged so inference fails loudly.
                ty(LogicalTypeId::Double)
            };
            bind.add_result_column(channel_map.name_for(name), logical)?;
        }

        let source_channels = files
            .iter()
            .map(|file| {
                let map = file
                    .channels()
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (c.name.to_ascii_lowercase(), i))
                    .collect::<HashMap<_, _>>();
                names
                    .iter()
                    .map(|name| map.get(&name.to_ascii_lowercase()).copied())
                    .collect()
            })
            .collect::<Vec<Vec<Option<usize>>>>();
        let session_offsets_ns = metadata
            .iter()
            .map(|file| file.clock_offset_ns.unwrap_or(0) - i128::from(session_base_ns))
            .collect::<Vec<_>>();
        let drivers = if config.session {
            files
                .iter()
                .map(DriverContext::load)
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        let lap_channels = files
            .iter()
            .map(|file| {
                matching_channel(
                    file.deref(),
                    &[
                        "lapnumber",
                        "lapnum",
                        "lapcount",
                        "lapcounter",
                        "currentlap",
                        "lap",
                    ],
                )
            })
            .collect::<Vec<_>>();

        let mut ranges = Vec::with_capacity(files.len());
        let mut total_rows = 0u64;
        for (fi, file) in files.iter().enumerate() {
            let duration = source_channels[fi]
                .iter()
                .flatten()
                .map(|&ci| file.channels()[ci].duration_ns)
                .max()
                .unwrap_or(0);
            let (local_start, local_requested_end) = if config.session {
                let offset = u64::try_from(session_offsets_ns[fi]).unwrap_or(0);
                (
                    start_ns.saturating_sub(offset),
                    requested_end.saturating_sub(offset),
                )
            } else {
                (start_ns, requested_end)
            };
            let end = local_requested_end.min(duration);
            let rows = if end <= local_start {
                0
            } else {
                ((end - local_start) as u128 * rate as u128).div_ceil(1_000_000_000) as u64
            };
            ranges.push((local_start, end, rows));
            total_rows = total_rows.saturating_add(rows);
        }
        bind.set_cardinality(total_rows, true)?;
        Ok(WideBind {
            files,
            names,
            source_channels,
            ranges,
            rate: rate as u64,
            linear: interpolation == "linear",
            include_filename,
            include_create_date,
            include_modified_at,
            map: channel_map,
            conversions,
            session_mode: config.session,
            session_key,
            session_offsets_ns,
            drivers,
            lap_channels,
        })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        let bind = init.get_bind_data::<WideBind>();
        let mut segments = Vec::new();
        for (file, &(_, _, rows)) in bind.ranges.iter().enumerate() {
            let mut row = 0;
            while row < rows {
                let len = (rows - row).min(VECTOR_SIZE);
                segments.push(WideSegment {
                    file,
                    row_start: row,
                    len,
                });
                row += len;
            }
        }
        init.set_max_threads(worker_count(segments.len()));
        let fixed_columns = if bind.session_mode {
            SESSION_FIXED_COLUMNS as usize
        } else {
            1 + usize::from(bind.include_filename)
                + usize::from(bind.include_create_date)
                + usize::from(bind.include_modified_at)
        };
        Ok(WideInit {
            next: AtomicUsize::new(0),
            segments,
            projected: projected(init, (bind.names.len() + fixed_columns) as u64),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let state = func.get_init_data();
        let segment_idx = state.next.fetch_add(1, Ordering::Relaxed);
        let Some(segment) = state.segments.get(segment_idx) else {
            output.set_len(0)?;
            return Ok(());
        };
        let bind = func.get_bind_data();
        let file = &bind.files[segment.file];
        let start_ns = bind.ranges[segment.file].0;
        let n = segment.len as usize;
        for (out_col, original) in state.projected.iter().copied().enumerate() {
            if out_col >= output.num_columns() {
                break;
            }
            if bind.session_mode {
                let file_time_ns = |row: usize| {
                    let source_row = segment.row_start + row as u64;
                    (start_ns as u128 + source_row as u128 * 1_000_000_000u128 / bind.rate as u128)
                        as u64
                };
                match original {
                    0 => {
                        let mut vector = output.flat_vector(out_col)?;
                        for row in 0..n {
                            vector.insert(row, bind.session_key.as_str())?;
                        }
                    }
                    1 => {
                        let offset = bind.session_offsets_ns[segment.file];
                        let mut vector = output.flat_vector(out_col)?;
                        let dst = &mut vector.typed_slice::<i64>()?[..n];
                        for (row, value) in dst.iter_mut().enumerate() {
                            *value = i64::try_from(i128::from(file_time_ns(row)) + offset)
                                .unwrap_or(i64::MAX);
                        }
                    }
                    2 => {
                        let mut vector = output.flat_vector(out_col)?;
                        let dst = &mut vector.typed_slice::<i64>()?[..n];
                        for (row, value) in dst.iter_mut().enumerate() {
                            *value = file_time_ns(row) as i64;
                        }
                    }
                    3 => {
                        let mut vector = output.flat_vector(out_col)?;
                        for row in 0..n {
                            vector.insert(row, file.path())?;
                        }
                    }
                    4..=6 => {
                        let mut vector = output.flat_vector(out_col)?;
                        for row in 0..n {
                            let reference = file.video_reference_at(file_time_ns(row));
                            match original {
                                4 => match reference.file_index {
                                    Some(value) => vector.typed_slice::<u32>()?[row] = value,
                                    None => vector.set_null(row)?,
                                },
                                5 => match reference.frame_index {
                                    Some(value) => vector.typed_slice::<u64>()?[row] = value,
                                    None => vector.set_null(row)?,
                                },
                                6 => match reference.sync_time {
                                    Some(value) => vector.typed_slice::<f64>()?[row] = value,
                                    None => vector.set_null(row)?,
                                },
                                _ => unreachable!(),
                            }
                        }
                    }
                    7 | 9 | 10 => {
                        let column = match original {
                            7 => "driver_id",
                            9 => "driver_name",
                            _ => "driver_license",
                        };
                        bind.drivers[segment.file].write_column(
                            file,
                            column,
                            output,
                            out_col,
                            (0..n).map(file_time_ns),
                        )?;
                    }
                    8 => {
                        let channel_index = bind.lap_channels[segment.file];
                        let mut vector = output.flat_vector(out_col)?;
                        for row in 0..n {
                            match channel_index
                                .and_then(|index| file.sample_at(index, file_time_ns(row), false))
                                .filter(|value| value.is_finite())
                            {
                                Some(value) => {
                                    vector.typed_slice::<i64>()?[row] = value.round() as i64
                                }
                                None => vector.set_null(row)?,
                            }
                        }
                    }
                    col if col >= SESSION_FIXED_COLUMNS
                        && (col - SESSION_FIXED_COLUMNS) < bind.names.len() as u64 =>
                    {
                        let wide_idx = (col - SESSION_FIXED_COLUMNS) as usize;
                        let mut vector = output.flat_vector(out_col)?;
                        if let Some(channel_idx) = bind.source_channels[segment.file][wide_idx] {
                            let conversion = bind.conversions.get(wide_idx).copied().flatten();
                            for row in 0..n {
                                if let Some(value) =
                                    file.sample_at(channel_idx, file_time_ns(row), bind.linear)
                                {
                                    vector.typed_slice::<f64>()?[row] = match conversion {
                                        Some((scale, offset)) => value * scale + offset,
                                        None => value,
                                    };
                                } else {
                                    vector.set_null(row)?;
                                }
                            }
                        } else {
                            for row in 0..n {
                                vector.set_null(row)?;
                            }
                        }
                    }
                    _ => unreachable!(),
                }
                continue;
            }
            let create_date_column = u64::from(bind.include_filename);
            let modified_at_column = create_date_column + u64::from(bind.include_create_date);
            let time_column = modified_at_column + u64::from(bind.include_modified_at);
            let channel_offset = time_column + 1;
            match original {
                0 if bind.include_filename => {
                    let mut vector = output.flat_vector(out_col)?;
                    for row in 0..n {
                        vector.insert(row, file.path())?;
                    }
                }
                col if bind.include_create_date && col == create_date_column => {
                    output.flat_vector(out_col)?.typed_slice::<i64>()?[..n]
                        .fill(file.create_date_micros);
                }
                col if bind.include_modified_at && col == modified_at_column => {
                    output.flat_vector(out_col)?.typed_slice::<i64>()?[..n]
                        .fill(file.modified_at_micros);
                }
                col if col == time_column => {
                    let mut vector = output.flat_vector(out_col)?;
                    let dst = &mut vector.typed_slice::<i64>()?[..n];
                    for (row, value) in dst.iter_mut().enumerate() {
                        let source_row = segment.row_start + row as u64;
                        *value = (start_ns as u128
                            + source_row as u128 * 1_000_000_000u128 / bind.rate as u128)
                            as i64;
                    }
                }
                col if col >= channel_offset
                    && (col - channel_offset) < bind.names.len() as u64 =>
                {
                    let wide_idx = (col - channel_offset) as usize;
                    let mut vector = output.flat_vector(out_col)?;
                    if let Some(channel_idx) = bind.source_channels[segment.file][wide_idx] {
                        // Only mapped channels are converted; everything else
                        // passes through exactly as decoded.
                        let conversion = bind.conversions.get(wide_idx).copied().flatten();
                        for row in 0..n {
                            let source_row = segment.row_start + row as u64;
                            let time_ns = (start_ns as u128
                                + source_row as u128 * 1_000_000_000u128 / bind.rate as u128)
                                as u64;
                            if let Some(value) = file.sample_at(channel_idx, time_ns, bind.linear) {
                                vector.typed_slice::<f64>()?[row] = match conversion {
                                    Some((scale, offset)) => value * scale + offset,
                                    None => value,
                                };
                            } else {
                                vector.set_null(row)?;
                            }
                        }
                    } else {
                        for row in 0..n {
                            vector.set_null(row)?;
                        }
                    }
                }
                _ => {
                    output.flat_vector(out_col)?.typed_slice::<i64>()?[..n].fill(segment_idx as i64)
                }
            }
        }
        output.set_len(n)?;
        Ok(())
    }

    fn supports_pushdown() -> bool {
        true
    }
    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar)])
    }
    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![
            ("rate".into(), ty(LogicalTypeId::Bigint)),
            ("channels".into(), ty(LogicalTypeId::Varchar)),
            ("start_ns".into(), ty(LogicalTypeId::Bigint)),
            ("end_ns".into(), ty(LogicalTypeId::Bigint)),
            ("interpolate".into(), ty(LogicalTypeId::Varchar)),
            ("max_gap_seconds".into(), ty(LogicalTypeId::Bigint)),
            ("filename".into(), ty(LogicalTypeId::Boolean)),
            ("add_filename_as_column".into(), ty(LogicalTypeId::Boolean)),
            ("timestamps".into(), ty(LogicalTypeId::Boolean)),
            ("unit_tags".into(), ty(LogicalTypeId::Boolean)),
            (
                "add_create_date_as_column".into(),
                ty(LogicalTypeId::Boolean),
            ),
            (
                "add_modified_at_as_column".into(),
                ty(LogicalTypeId::Boolean),
            ),
            ("create_date_from".into(), ty(LogicalTypeId::Timestamp)),
            ("create_date_to".into(), ty(LogicalTypeId::Timestamp)),
            // Advanced: opt-in channel renaming and unit conversion. Inline
            // rules or a path to a rules file.
            ("channel_map".into(), ty(LogicalTypeId::Varchar)),
        ])
    }
}

// ── telemetry_column_comments: unit metadata as DDL ────────────────
//
// DuckDB cannot attach comments to a table function's result columns, so a
// query that wants unit metadata to persist has to materialise a table and
// then comment its columns. This emits the exact `COMMENT ON COLUMN`
// statements for that, so units travel with the table instead of living only
// in a query someone has to remember to re-read.
//
//   CREATE TABLE laps AS SELECT * FROM read_telemetry('run.pds');
//   -- then execute each statement from:
//   SELECT ddl FROM telemetry_column_comments('run.pds', 'laps');

struct CommentsBind {
    /// (column, unit, comment DDL, KV_METADATA payload, channel_map rule)
    statements: Vec<(String, String, String, String, String)>,
}

struct CommentsInit {
    next: AtomicUsize,
}

struct CommentsScan;

impl TelemetryTable for CommentsScan {
    type BindData = CommentsBind;
    type InitData = CommentsInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        let pattern = bind
            .get_parameter(0)?
            .get::<String>()?
            .ok_or("path must not be NULL")?;
        let table = bind
            .get_parameter(1)?
            .get::<String>()?
            .ok_or("path must not be NULL")?;
        let files = open_paths(bind, &pattern, None, None, None)?;
        let map = named_channel_map(bind)?;
        // Scope the output to a channel subset, so the generated DDL matches a
        // table materialised with the same `channels` filter instead of naming
        // columns that table does not have.
        let filter = parse_channel_filter(named_string(bind, "channels")?.as_deref());

        for (name, logical) in [
            ("column_name", LogicalTypeId::Varchar),
            ("unit", LogicalTypeId::Varchar),
            // COMMENT ON COLUMN: lives in the DuckDB catalog, queryable via
            // duckdb_columns(), but lost by COPY ... TO parquet.
            ("ddl", LogicalTypeId::Varchar),
            // KV_METADATA payload: survives export to Parquet, where a column
            // comment would not. Use with COPY ... (FORMAT PARQUET, KV_METADATA ...).
            ("kv_metadata", LogicalTypeId::Varchar),
            // The channel_map rule that reproduces this column's unit, so a
            // map can be recovered from the file rather than written by hand.
            ("channel_map_rule", LogicalTypeId::Varchar),
        ] {
            bind.add_result_column(name, ty(logical))?;
        }

        // Deduplicate by column name: the same channel can appear in several
        // files of a glob, and a table has one column per name.
        let mut seen = HashSet::new();
        let mut columns: Vec<(String, String, UnitSource, f64, u64)> = Vec::new();
        for file in &files {
            for channel in file.channels() {
                let column = map.name_for(&channel.name).to_owned();
                // Match on either the source or the mapped name, so a filter
                // works whether the caller thinks in file or mapped names.
                if !filter.is_empty()
                    && !filter.contains(&channel.name.to_ascii_lowercase())
                    && !filter.contains(&column.to_ascii_lowercase())
                {
                    continue;
                }
                let (unit, source) =
                    map.unit_for(&channel.name, &channel.unit, channel.unit_source);
                if !seen.insert(column.clone()) {
                    continue;
                }
                columns.push((
                    column,
                    unit,
                    source,
                    channel.frequency_hz().unwrap_or(0.0),
                    channel.first_period_ns().unwrap_or(0),
                ));
            }
        }

        let statements = columns
            .into_iter()
            .map(|(column, unit, source, frequency_hz, sample_period_ns)| {
                let mut payload = channel_map::unit_payload(&unit, source);
                payload.push_str(&format!(
                    "; native_frequency_hz={frequency_hz}; native_sample_period_ns={sample_period_ns}"
                ));
                let ddl = format!(
                    "COMMENT ON COLUMN {} IS '{}';",
                    channel_map::quote_qualified(&table, &column),
                    channel_map::escape_literal(&payload)
                );
                let rule = if unit.is_empty() {
                    String::new()
                } else {
                    format!("{column} -> {column} [{unit}]")
                };
                (column, unit, ddl, payload, rule)
            })
            .collect::<Vec<_>>();
        bind.set_cardinality(statements.len() as u64, true)?;
        Ok(CommentsBind { statements })
    }

    fn init(_init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        Ok(CommentsInit {
            next: AtomicUsize::new(0),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let bind = func.get_bind_data();
        let state = func.get_init_data();
        let start = state.next.fetch_add(VECTOR_SIZE as usize, Ordering::SeqCst);
        if start >= bind.statements.len() {
            output.set_len(0)?;
            return Ok(());
        }
        let end = (start + VECTOR_SIZE as usize).min(bind.statements.len());
        for (row, (column, unit, ddl, payload, rule)) in
            bind.statements[start..end].iter().enumerate()
        {
            output.flat_vector(0)?.insert(row, column.as_str())?;
            output.flat_vector(1)?.insert(row, unit.as_str())?;
            output.flat_vector(2)?.insert(row, ddl.as_str())?;
            output.flat_vector(3)?.insert(row, payload.as_str())?;
            output.flat_vector(4)?.insert(row, rule.as_str())?;
        }
        output.set_len(end - start)?;
        Ok(())
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar), ty(LogicalTypeId::Varchar)])
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![
            ("channel_map".into(), ty(LogicalTypeId::Varchar)),
            ("channels".into(), ty(LogicalTypeId::Varchar)),
        ])
    }
}

// ── write_telemetry: export a source to a telemetry file ───────────
//
// Counterpart to `read_telemetry`. Only MoTeC LD output is supported today;
// the `format` argument exists so PDS/VBO writers can slot in without a
// breaking signature change.

struct WriteBind {
    files: Vec<InputFile>,
    output: String,
    metadata: MotecMetadata,
    /// SQL rows: [source, target name, target unit].
    channel_mapping: Vec<Vec<String>>,
    /// SQL rows: [left source, right source, target name, target unit].
    sum_channels: Vec<Vec<String>>,
    include_unmapped: bool,
    exclude_channels: Vec<String>,
}

enum ExportInputs {
    Direct(usize),
    Sum(usize, usize),
}

struct ExportChannel {
    inputs: ExportInputs,
    scale: f64,
    offset: f64,
}

/// A SQL-declared projection over a telemetry source. It gives the existing LD
/// writer renamed, converted and derived channels without teaching the writer
/// about SQL or any particular car schema.
struct ExportSource {
    source: SourceRef,
    channels: Vec<Channel>,
    exports: Vec<ExportChannel>,
}

fn affine_conversion(from: &str, to: &str) -> Result<(f64, f64), Box<dyn Error>> {
    if from.eq_ignore_ascii_case(to) || units::normalize(from) == units::normalize(to) {
        return Ok((1.0, 0.0));
    }
    let offset = units::convert(0.0, from, to)?;
    let scale = units::convert(1.0, from, to)? - offset;
    Ok((scale, offset))
}

impl ExportSource {
    fn new(
        source: SourceRef,
        mapping: &[Vec<String>],
        sums: &[Vec<String>],
        include_unmapped: bool,
        exclude_channels: &[String],
    ) -> Result<Self, Box<dyn Error>> {
        if mapping.is_empty() && sums.is_empty() && exclude_channels.is_empty() {
            return Ok(Self {
                channels: source.channels().to_vec(),
                exports: (0..source.channels().len())
                    .map(|index| ExportChannel {
                        inputs: ExportInputs::Direct(index),
                        scale: 1.0,
                        offset: 0.0,
                    })
                    .collect(),
                source,
            });
        }
        let find = |name: &str| {
            source
                .channels()
                .iter()
                .position(|channel| channel.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("export source channel not found: {name}"))
        };
        let mut channels = Vec::with_capacity(source.channels().len() + sums.len());
        let mut exports = Vec::with_capacity(source.channels().len() + sums.len());
        let mut target_names = HashSet::new();
        let mut mapped_sources = HashSet::new();
        let excluded = exclude_channels
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect::<HashSet<_>>();

        for row in mapping {
            let index = find(&row[0])?;
            mapped_sources.insert(index);
            let original = &source.channels()[index];
            let target_name = row[1].trim();
            let target_unit = row[2].trim();
            if target_name.is_empty() {
                return Err(format!("empty target name for {}", row[0]).into());
            }
            if !target_names.insert(target_name.to_ascii_lowercase()) {
                return Err(format!("duplicate export target channel: {target_name}").into());
            }
            let unit = if target_unit.is_empty() {
                original.unit.as_str()
            } else {
                target_unit
            };
            let (scale, offset) = affine_conversion(&original.unit, unit)?;
            let mut channel = original.clone();
            channel.name = target_name.to_owned();
            channel.unit = unit.to_owned();
            if !target_unit.is_empty() {
                channel.unit_source = UnitSource::Declared;
            }
            if scale != 1.0 || offset != 0.0 {
                channel.sample_type = SampleType::F64;
            }
            channels.push(channel);
            exports.push(ExportChannel {
                inputs: ExportInputs::Direct(index),
                scale,
                offset,
            });
        }

        if include_unmapped {
            for (index, original) in source.channels().iter().enumerate() {
                if mapped_sources.contains(&index)
                    || excluded.contains(&original.name.to_ascii_lowercase())
                {
                    continue;
                }
                if !target_names.insert(original.name.to_ascii_lowercase()) {
                    return Err(
                        format!("duplicate export target channel: {}", original.name).into(),
                    );
                }
                channels.push(original.clone());
                exports.push(ExportChannel {
                    inputs: ExportInputs::Direct(index),
                    scale: 1.0,
                    offset: 0.0,
                });
            }
        }

        for row in sums {
            let left_index = find(&row[0])?;
            let right_index = find(&row[1])?;
            let left = &source.channels()[left_index];
            let right = &source.channels()[right_index];
            if left.chunks.len() != right.chunks.len()
                || left.sample_count != right.sample_count
                || left.chunks.iter().zip(&right.chunks).any(|(a, b)| {
                    a.sample_period_ns != b.sample_period_ns
                        || a.sample_count != b.sample_count
                        || a.time_base_ns != b.time_base_ns
                })
            {
                return Err(
                    format!("cannot sum {} and {}: sample clocks differ", row[0], row[1]).into(),
                );
            }
            if units::normalize(&left.unit) != units::normalize(&right.unit) {
                return Err(format!(
                    "cannot sum {} [{}] and {} [{}]: units differ",
                    row[0], left.unit, row[1], right.unit
                )
                .into());
            }
            let target_name = row[2].trim();
            let target_unit = row[3].trim();
            if target_name.is_empty() || target_unit.is_empty() {
                return Err("sum_channels target name and unit cannot be empty".into());
            }
            if !target_names.insert(target_name.to_ascii_lowercase()) {
                return Err(format!("duplicate export target channel: {target_name}").into());
            }
            let (scale, offset) = affine_conversion(&left.unit, target_unit)?;
            let mut channel = left.clone();
            channel.name = target_name.to_owned();
            channel.unit = target_unit.to_owned();
            channel.unit_source = UnitSource::Declared;
            channel.sample_type = SampleType::F64;
            channels.push(channel);
            exports.push(ExportChannel {
                inputs: ExportInputs::Sum(left_index, right_index),
                scale,
                offset,
            });
        }

        Ok(Self {
            source,
            channels,
            exports,
        })
    }
}

impl TelemetrySource for ExportSource {
    fn path(&self) -> &str {
        self.source.path()
    }
    fn format(&self) -> &'static str {
        self.source.format()
    }
    fn channels(&self) -> &[Channel] {
        &self.channels
    }
    fn decode(&self, channel_index: usize, chunk_index: usize, local_index: u64) -> f64 {
        let export = &self.exports[channel_index];
        let value = match export.inputs {
            ExportInputs::Direct(index) => self.source.decode(index, chunk_index, local_index),
            ExportInputs::Sum(left, right) => {
                self.source.decode(left, chunk_index, local_index)
                    + self.source.decode(right, chunk_index, local_index)
            }
        };
        value * export.scale + export.offset
    }
}

struct WriteInit {
    done: AtomicUsize,
}

struct WriteScan;

impl TelemetryTable for WriteScan {
    type BindData = WriteBind;
    type InitData = WriteInit;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn Error>> {
        let pattern = bind
            .get_parameter(0)?
            .get::<String>()?
            .ok_or("path must not be NULL")?;
        let output = bind
            .get_parameter(1)?
            .get::<String>()?
            .ok_or("path must not be NULL")?;

        // Default to the output file's extension, then fall back to motec.
        let requested = named_string(bind, "format")?.unwrap_or_else(|| {
            match Path::new(&output)
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "pds" => "pds".into(),
                "vbo" => "vbo".into(),
                _ => "motec".into(),
            }
        });
        let format = requested.to_ascii_lowercase();
        if format != "motec" && format != "ld" {
            return Err(format!(
                "write_telemetry currently supports format 'motec' only, got '{requested}'"
            )
            .into());
        }

        let files = open_paths(bind, &pattern, None, None, None)?;
        if files.len() != 1 {
            return Err(format!(
                "write_telemetry writes one file at a time but {} matched {pattern}",
                files.len()
            )
            .into());
        }
        for (name, logical) in [
            ("source", LogicalTypeId::Varchar),
            ("output", LogicalTypeId::Varchar),
            ("format", LogicalTypeId::Varchar),
            ("channels", LogicalTypeId::UBigint),
            ("samples", LogicalTypeId::UBigint),
            ("bytes", LogicalTypeId::UBigint),
            ("sidecar", LogicalTypeId::Varchar),
            ("sidecar_bytes", LogicalTypeId::UBigint),
        ] {
            bind.add_result_column(name, ty(logical))?;
        }
        bind.set_cardinality(1, true)?;
        let channel_mapping = named_string_rows(bind, "channel_mapping", 3)?;
        let sum_channels = named_string_rows(bind, "sum_channels", 4)?;
        let include_unmapped = named_bool(bind, "include_unmapped")?.unwrap_or(false);
        let exclude_channels = named_string_list(bind, "exclude_channels")?;
        let metadata = MotecMetadata {
            driver: named_string(bind, "driver")?.unwrap_or_default(),
            vehicle: named_string(bind, "vehicle")?.unwrap_or_default(),
            vehicle_number: named_string(bind, "vehicle_number")?.unwrap_or_default(),
            team: named_string(bind, "team")?.unwrap_or_default(),
            venue: named_string(bind, "venue")?.unwrap_or_default(),
            event: named_string(bind, "event")?.unwrap_or_default(),
            session: named_string(bind, "session")?.unwrap_or_default(),
            short_comment: named_string(bind, "comment")?.unwrap_or_default(),
            date: named_string(bind, "date")?.unwrap_or_default(),
            time: named_string(bind, "time")?.unwrap_or_default(),
            ..Default::default()
        };
        Ok(WriteBind {
            files,
            output,
            metadata,
            channel_mapping,
            sum_channels,
            include_unmapped,
            exclude_channels,
        })
    }

    fn init(_init: &InitInfo) -> Result<Self::InitData, Box<dyn Error>> {
        Ok(WriteInit {
            done: AtomicUsize::new(0),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn Error>> {
        let state = func.get_init_data();
        // Writing has a side effect, so run it exactly once.
        if state.done.fetch_add(1, Ordering::SeqCst) != 0 {
            output.set_len(0)?;
            return Ok(());
        }
        let bind = func.get_bind_data();
        let input = &bind.files[0];
        let source = ExportSource::new(
            Arc::clone(&input.source),
            &bind.channel_mapping,
            &bind.sum_channels,
            bind.include_unmapped,
            &bind.exclude_channels,
        )?;
        let bytes = write_motec_bytes(&source, &bind.metadata)?;
        std::fs::write(&bind.output, &bytes)?;
        let sidecar = motec_sidecar_path(&bind.output);
        // Infer beacons from the full input even when the SQL projection omits
        // lap channels from the LD output.
        let sidecar_bytes = write_motec_ldx_bytes(input.source.as_ref(), &bind.metadata);
        std::fs::write(&sidecar, &sidecar_bytes)?;

        let channels = source
            .channels()
            .iter()
            .filter(|channel| channel.sample_count > 0)
            .count() as u64;
        let samples = source
            .channels()
            .iter()
            .map(|channel| channel.sample_count)
            .sum::<u64>();

        output.flat_vector(0)?.insert(0, input.path())?;
        output.flat_vector(1)?.insert(0, bind.output.as_str())?;
        output.flat_vector(2)?.insert(0, "motec")?;
        output.flat_vector(3)?.typed_slice::<u64>()?[0] = channels;
        output.flat_vector(4)?.typed_slice::<u64>()?[0] = samples;
        output.flat_vector(5)?.typed_slice::<u64>()?[0] = bytes.len() as u64;
        output
            .flat_vector(6)?
            .insert(0, sidecar.to_string_lossy().as_ref())?;
        output.flat_vector(7)?.typed_slice::<u64>()?[0] = sidecar_bytes.len() as u64;
        output.set_len(1)?;
        Ok(())
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![ty(LogicalTypeId::Varchar), ty(LogicalTypeId::Varchar)])
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        let string_list = LogicalTypeHandle::list(&ty(LogicalTypeId::Varchar));
        let string_rows = LogicalTypeHandle::list(&string_list);
        Some(vec![
            ("format".into(), ty(LogicalTypeId::Varchar)),
            ("channel_mapping".into(), string_rows),
            ("include_unmapped".into(), ty(LogicalTypeId::Boolean)),
            ("exclude_channels".into(), string_list),
            (
                "sum_channels".into(),
                LogicalTypeHandle::list(&LogicalTypeHandle::list(&ty(LogicalTypeId::Varchar))),
            ),
            ("driver".into(), ty(LogicalTypeId::Varchar)),
            ("vehicle".into(), ty(LogicalTypeId::Varchar)),
            ("vehicle_number".into(), ty(LogicalTypeId::Varchar)),
            ("team".into(), ty(LogicalTypeId::Varchar)),
            ("venue".into(), ty(LogicalTypeId::Varchar)),
            ("event".into(), ty(LogicalTypeId::Varchar)),
            ("session".into(), ty(LogicalTypeId::Varchar)),
            ("comment".into(), ty(LogicalTypeId::Varchar)),
            ("date".into(), ty(LogicalTypeId::Varchar)),
            ("time".into(), ty(LogicalTypeId::Varchar)),
        ])
    }
}

#[duckdb_entrypoint_c_api_v2(extension_name = "motorsport_telemetry", api_version = "v2.0.0")]
pub fn extension_entrypoint(extension: &Extension) -> Result<(), Box<dyn Error>> {
    table::register::<ChannelsScan>(extension, "telemetry_metadata", None)?;
    table::register::<SessionMetadataScan>(extension, "telemetry_session_metadata", None)?;
    table::register::<FileMetadataScan>(extension, "telemetry_file_metadata", None)?;
    table::register::<LapsScan>(extension, "telemetry_laps", None)?;
    #[cfg(not(target_os = "emscripten"))]
    table::register::<NormalizedScan>(extension, "read_telemetry_normalized", None)?;
    table::register::<SamplesScan>(extension, "telemetry_samples", None)?;
    for (name, format, session) in [
        ("read_telemetry", None, false),
        ("read_telemetry_session", None, true),
        ("read_cosworth", Some("pds"), false),
        ("read_motec", Some("motec"), false),
        ("read_vbo", Some("vbo"), false),
    ] {
        table::register::<WideScan>(extension, name, Some(ReaderConfig { format, session }))?;
    }
    #[cfg(not(target_os = "emscripten"))]
    for name in ["read_aim", "read_aimd"] {
        table::register::<WideScan>(
            extension,
            name,
            Some(ReaderConfig {
                format: Some("aimd"),
                session: false,
            }),
        )?;
    }
    table::register::<WriteScan>(extension, "write_telemetry", None)?;
    table::register::<CommentsScan>(extension, "telemetry_column_comments", None)?;
    table::register::<unit_sql::UnitsScan>(extension, "telemetry_units", None)?;
    unit_sql::register(extension)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use motorsport_telemetry_core::Chunk;

    struct Synthetic {
        channels: Vec<Channel>,
        values: Vec<Vec<Vec<f64>>>,
    }

    impl TelemetrySource for Synthetic {
        fn path(&self) -> &str {
            "synthetic"
        }
        fn format(&self) -> &'static str {
            "synthetic"
        }
        fn channels(&self) -> &[Channel] {
            &self.channels
        }
        fn decode(&self, channel_index: usize, chunk_index: usize, local_index: u64) -> f64 {
            self.values[channel_index][chunk_index][local_index as usize]
        }
    }

    /// A single-chunk channel at 1 Hz holding `values`, named/unit-tagged later.
    fn named(name: &str, unit: &str, values: &[f64]) -> (Channel, Vec<Vec<f64>>) {
        let count = values.len() as u64;
        (
            Channel {
                id: 1,
                name: name.into(),
                unit: unit.into(),
                unit_source: if unit.is_empty() {
                    UnitSource::Unknown
                } else {
                    UnitSource::Declared
                },
                sample_type: SampleType::F64,
                chunks: vec![Chunk {
                    sample_period_ns: 1_000_000_000,
                    sample_count: count,
                    data_ptr: 0,
                    sample_base: 0,
                    time_base_ns: 0,
                }],
                sample_count: count,
                duration_ns: count * 1_000_000_000,
            },
            vec![values.to_vec()],
        )
    }

    fn source(parts: Vec<(Channel, Vec<Vec<f64>>)>) -> SourceRef {
        let (channels, values) = parts.into_iter().unzip();
        Arc::new(Synthetic { channels, values })
    }

    // ── affine_conversion ────────────────────────────────────────────

    #[test]
    fn affine_conversion_reproduces_units_convert_exactly() {
        // The writer applies decode's projected value as `v * scale + offset`;
        // that must equal `units::convert(v, from, to)` for every value, or
        // projected exports would drift from the truthful conversion.
        for (from, to) in [
            ("m/s", "km/h"),
            ("km/h", "m/s"),
            ("°C", "°F"),
            ("°F", "°C"),
            ("Pa", "bar"),
            ("m", "mm"),
        ] {
            let (scale, offset) = affine_conversion(from, to).unwrap();
            for value in [-100.0, -12.5, 0.0, 0.2, 100.0, 273.15, 1e3] {
                let linear = value * scale + offset;
                let conv = units::convert(value, from, to).unwrap();
                assert!(
                    (linear - conv).abs() <= 1e-9 * (1.0 + conv.abs()),
                    "{from}->{to} at {value}: linear {linear} vs convert {conv}"
                );
            }
        }
    }

    #[test]
    fn affine_conversion_is_identity_for_same_unit_and_spellings() {
        assert_eq!(affine_conversion("m/s", "m/s").unwrap(), (1.0, 0.0));
        // Case-insensitive.
        assert_eq!(affine_conversion("M/S", "m/s").unwrap(), (1.0, 0.0));
        // Alias vs canonical of the same unit.
        assert_eq!(affine_conversion("°C", "Celsius").unwrap(), (1.0, 0.0));
    }

    #[test]
    fn affine_conversion_rejects_unknown_and_mismatched_units() {
        assert!(affine_conversion("m/s", "nonexistent").is_err());
        assert!(affine_conversion("nonexistent", "m/s").is_err());
        // Different dimensions (speed vs pressure) must not silently convert.
        assert!(affine_conversion("m/s", "bar").is_err());
    }

    // ── ExportSource ─────────────────────────────────────────────────

    #[test]
    fn direct_mapping_renames_converts_and_follows_unity() {
        let (mut spd, sv) = named("Speed", "m/s", &[10.0, 20.0]);
        spd.sample_type = SampleType::I32; // integer raw storage stays integer-ish
        let src = source(vec![(spd, sv)]);
        let mapping = vec![vec!["Speed".into(), "Ground Speed".into(), "km/h".into()]];
        let ext = ExportSource::new(Arc::clone(&src), &mapping, &[], false, &[]).unwrap();
        assert_eq!(ext.channels().len(), 1);
        let ch = &ext.channels()[0];
        assert_eq!(ch.name, "Ground Speed");
        assert_eq!(ch.unit, "km/h");
        assert_eq!(ch.unit_source, UnitSource::Declared);
        // A non-identity conversion forces f64 so the scale cannot truncate.
        assert_eq!(ch.sample_type, SampleType::F64);
        assert_eq!(ext.decode(0, 0, 0), 36.0);
        assert_eq!(ext.decode(0, 0, 1), 72.0);
    }

    #[test]
    fn sum_channel_adds_sources_and_converts_the_total() {
        let (mut l, lv) = named("Left", "m/s", &[1.0, 2.0]);
        l.unit = "m/s".into();
        l.unit_source = UnitSource::Declared;
        let (mut r, rv) = named("Right", "m/s", &[3.0, 4.0]);
        r.unit = "m/s".into();
        r.unit_source = UnitSource::Declared;
        let src = source(vec![(l, lv), (r, rv)]);
        let sums = vec![vec![
            "Left".into(),
            "Right".into(),
            "Total".into(),
            "km/h".into(),
        ]];
        let ext = ExportSource::new(Arc::clone(&src), &[], &sums, false, &[]).unwrap();
        assert_eq!(ext.channels().len(), 1);
        assert_eq!(ext.channels()[0].name, "Total");
        assert_eq!(ext.channels()[0].unit, "km/h");
        assert_eq!(ext.channels()[0].sample_type, SampleType::F64);
        // (1+3) m/s -> 14.4 km/h; (2+4) m/s -> 21.6 km/h.
        assert!((ext.decode(0, 0, 0) - 14.4).abs() < 1e-9);
        assert!((ext.decode(0, 0, 1) - 21.6).abs() < 1e-9);
    }

    #[test]
    fn channels_and_exports_stay_aligned_under_mixed_projection() {
        let mk = |name: &str, unit: &str, vals: &[f64]| named(name, unit, vals);
        let src = source(vec![
            mk("Speed", "m/s", &[10.0, 20.0]),
            mk("Steer", "rad", &[0.5, 1.0]),
            mk("T1", "K", &[300.0, 310.0]),
            mk("T2", "K", &[260.0, 270.0]),
        ]);
        let mapping = vec![vec!["Speed".into(), "Ground Speed".into(), "km/h".into()]];
        let sums = vec![vec!["T1".into(), "T2".into(), "Tsum".into(), "°C".into()]];
        let ext = ExportSource::new(Arc::clone(&src), &mapping, &sums, true, &[]).unwrap();
        let names: Vec<_> = ext.channels().iter().map(|c| c.name.as_str()).collect();
        // Mappings first, then unmapped (Steer, T1, T2), then sums.
        assert_eq!(names, vec!["Ground Speed", "Steer", "T1", "T2", "Tsum"]);

        // Each exported index must decode against its own export entry, proving
        // the channels[]/exports[] vectors never drift out of alignment.
        assert_eq!(ext.decode(0, 0, 0), 36.0); // Speed converted
        assert_eq!(ext.decode(1, 0, 0), 0.5); // Steer passthrough
        assert_eq!(ext.decode(2, 0, 0), 300.0); // T1 passthrough
        assert_eq!(ext.decode(3, 0, 0), 260.0); // T2 passthrough
        let expected = units::convert(560.0, "K", "°C").unwrap();
        assert!((ext.decode(4, 0, 0) - expected).abs() < 1e-9); // (T1+T2)
    }

    #[test]
    fn empty_projection_passes_every_channel_through_untouched() {
        let src = source(vec![
            named("A", "m/s", &[1.0, 2.0]),
            named("B", "m/s", &[3.0, 4.0]),
        ]);
        let ext = ExportSource::new(Arc::clone(&src), &[], &[], false, &[]).unwrap();
        assert_eq!(ext.channels().len(), 2);
        assert_eq!(ext.channels()[0].name, "A");
        assert_eq!(ext.channels()[1].unit, "m/s");
        assert_eq!(ext.channels()[1].unit_source, UnitSource::Declared);
        assert_eq!(ext.decode(0, 0, 0), 1.0);
        assert_eq!(ext.decode(1, 0, 1), 4.0);
    }

    #[test]
    fn include_unmapped_and_exclude_control_the_projection() {
        let src = source(vec![
            named("A", "m/s", &[1.0, 2.0]),
            named("B", "m/s", &[3.0, 4.0]),
            named("C", "m/s", &[5.0, 6.0]),
        ]);
        let mapping = vec![vec!["A".into(), "X".into(), "m/s".into()]];

        let only_mapped = ExportSource::new(Arc::clone(&src), &mapping, &[], false, &[]).unwrap();
        let names: Vec<_> = only_mapped
            .channels()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["X"]);

        let all = ExportSource::new(Arc::clone(&src), &mapping, &[], true, &[]).unwrap();
        let names: Vec<_> = all.channels().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["X", "B", "C"]);

        // Exclusion is case-insensitive and drops the unmapped channel only.
        let excluded =
            ExportSource::new(Arc::clone(&src), &mapping, &[], true, &["b".into()]).unwrap();
        let names: Vec<_> = excluded
            .channels()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["X", "C"]);
    }

    #[test]
    fn export_rejects_bad_projections() {
        let (mut x, xv) = named("A", "m/s", &[1.0, 2.0]);
        x.unit_source = UnitSource::Declared;
        let (mut y, yv) = named("B", "m/s", &[3.0, 4.0]);
        y.unit_source = UnitSource::Declared;
        let (mut z, zv) = named("C", "kg", &[5.0, 6.0]);
        z.unit_source = UnitSource::Declared;
        let src = source(vec![
            (x.clone(), xv.clone()),
            (y.clone(), yv.clone()),
            (z.clone(), zv.clone()),
        ]);

        // Unknown source channel.
        assert!(ExportSource::new(
            Arc::clone(&src),
            &[vec!["Nope".into(), "X".into(), "m/s".into()]],
            &[],
            false,
            &[]
        )
        .is_err());
        // Empty target name.
        assert!(ExportSource::new(
            Arc::clone(&src),
            &[vec!["A".into(), "  ".into(), "m/s".into()]],
            &[],
            false,
            &[]
        )
        .is_err());
        // Duplicate target names, even under different casing.
        assert!(ExportSource::new(
            Arc::clone(&src),
            &[
                vec!["A".into(), "X".into(), "m/s".into()],
                vec!["B".into(), "x".into(), "m/s".into()]
            ],
            &[],
            false,
            &[]
        )
        .is_err());
        // Mapping across incompatible dimensions.
        assert!(ExportSource::new(
            Arc::clone(&src),
            &[vec!["A".into(), "X".into(), "kg".into()]],
            &[],
            false,
            &[]
        )
        .is_err());
        // Sum sources on different sample clocks.
        let (mut slow, slowv) = named("Slow", "m/s", &[7.0, 8.0]);
        slow.chunks[0].sample_period_ns = 2_000_000_000;
        slow.unit_source = UnitSource::Declared;
        let src2 = source(vec![(x.clone(), xv.clone()), (slow, slowv)]);
        assert!(ExportSource::new(
            Arc::clone(&src2),
            &[],
            &[vec!["A".into(), "Slow".into(), "Sum".into(), "m/s".into()]],
            false,
            &[]
        )
        .is_err());
        // Sum sources with incompatible dimensions.
        let src3 = source(vec![(x.clone(), xv.clone()), (z.clone(), zv.clone())]);
        assert!(ExportSource::new(
            Arc::clone(&src3),
            &[],
            &[vec!["A".into(), "C".into(), "Sum".into(), "m/s".into()]],
            false,
            &[]
        )
        .is_err());
    }

    #[test]
    fn sum_with_identical_units_and_clocks_needs_no_conversion() {
        let (mut l, lv) = named("L", "m/s", &[1.0, 2.0]);
        l.unit_source = UnitSource::Declared;
        let (mut r, rv) = named("R", "m/s", &[3.0, 4.0]);
        r.unit_source = UnitSource::Declared;
        let src = source(vec![(l, lv), (r, rv)]);
        let sums = vec![vec!["L".into(), "R".into(), "LR".into(), "m/s".into()]];
        let ext = ExportSource::new(Arc::clone(&src), &[], &sums, false, &[]).unwrap();
        let ch = &ext.channels()[0];
        assert_eq!(ch.unit, "m/s");
        assert_eq!(ch.unit_source, UnitSource::Declared);
        assert_eq!(ext.decode(0, 0, 0), 4.0);
    }
}
