// SPDX-License-Identifier: GPL-2.0-or-later

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::mem::size_of;

use zerocopy::FromBytes;

use crate::hive::{HiveBaseBlockPrefix, HiveFileFormats, HiveFileTypes, PRIMARY_BASE_BLOCK_SIZE};
use crate::Hive;

const SECTOR_SIZE: usize = size_of::<HiveBaseBlockPrefix>();
const BIN_ALIGNMENT: usize = 4096;
const ENTRY_HEADER_SIZE: usize = 40;
const MIN_ENTRY_SIZE: usize = 2 * SECTOR_SIZE;
const BIN_HEADER_SIZE: usize = 32;
const HALF_SEQUENCE_RANGE: u32 = 1 << 31;

/// The suffix of a transaction log accompanying a primary hive.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LogSlot {
    Log,
    Log1,
    Log2,
}

impl LogSlot {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Log1 => "log1",
            Self::Log2 => "log2",
        }
    }
}

/// Borrowed transaction log data. Its provenance must be established by the caller.
#[derive(Clone, Copy, Debug)]
pub struct HiveLog<'a> {
    pub slot: LogSlot,
    pub bytes: &'a [u8],
}

/// Resource limits for a single replay. The hive byte limit bounds input and output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplayLimits {
    pub max_hive_bytes: usize,
    pub max_log_bytes: usize,
    pub max_input_bytes: usize,
    pub max_entries: usize,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            max_hive_bytes: 256 * 1024 * 1024,
            max_log_bytes: 128 * 1024 * 1024,
            max_input_bytes: 512 * 1024 * 1024,
            max_entries: 16_384,
        }
    }
}

/// Whether a primary was already clean or a recovered copy can be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayStatus {
    Clean,
    Recovered,
    Partial,
    Unrecovered,
}

impl ReplayStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Recovered => "recovered",
            Self::Partial => "partial",
            Self::Unrecovered => "unrecovered",
        }
    }
}

/// A stable explanation for an outcome, a discarded log, or a stop in a recovered prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayReason {
    NoLogs,
    Ambiguous,
    Stale,
    MissingSequence,
    InvalidChecksum,
    InvalidEntryHash,
    Truncated,
    InvalidStructure,
    Unsupported,
    LimitExceeded,
}

impl ReplayReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoLogs => "no_logs",
            Self::Ambiguous => "ambiguous",
            Self::Stale => "stale",
            Self::MissingSequence => "missing_sequence",
            Self::InvalidChecksum => "invalid_checksum",
            Self::InvalidEntryHash => "invalid_entry_hash",
            Self::Truncated => "truncated",
            Self::InvalidStructure => "invalid_structure",
            Self::Unsupported => "unsupported",
            Self::LimitExceeded => "limit_exceeded",
        }
    }
}

/// Recognized registry transaction log formats.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogFormat {
    Hvle,
    Dirt,
}

impl LogFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hvle => "hvle",
            Self::Dirt => "dirt",
        }
    }
}

/// How a candidate log contributed to the recovered hive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogDisposition {
    Applied,
    Ignored,
    Rejected,
}

impl LogDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Ignored => "ignored",
            Self::Rejected => "rejected",
        }
    }
}

/// A log's accepted sequence range and, when available, the first stopping point.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogDecision {
    pub slot: LogSlot,
    pub format: Option<LogFormat>,
    pub disposition: LogDisposition,
    pub reason: Option<ReplayReason>,
    pub first_sequence: Option<u32>,
    pub last_sequence: Option<u32>,
    pub offset: Option<usize>,
    pub sequence: Option<u32>,
}

impl LogDecision {
    fn new(slot: LogSlot) -> Self {
        Self {
            slot,
            format: None,
            disposition: LogDisposition::Ignored,
            reason: None,
            first_sequence: None,
            last_sequence: None,
            offset: None,
            sequence: None,
        }
    }

    fn reject(&mut self, reason: ReplayReason) {
        self.disposition = LogDisposition::Rejected;
        self.reason = Some(reason);
    }
}

/// The result of attempting to replay a hive. A recovered buffer is returned only after validation.
#[derive(Debug)]
pub struct ReplayOutcome {
    pub status: ReplayStatus,
    pub recovered: Option<Vec<u8>>,
    pub primary_sequences: Option<(u32, u32)>,
    pub last_applied_sequence: Option<u32>,
    pub recovered_sequences: Option<(u32, u32)>,
    pub entries_applied: usize,
    pub reason: Option<ReplayReason>,
    pub logs: Vec<LogDecision>,
}

impl ReplayOutcome {
    fn new() -> Self {
        Self {
            status: ReplayStatus::Unrecovered,
            recovered: None,
            primary_sequences: None,
            last_applied_sequence: None,
            recovered_sequences: None,
            entries_applied: 0,
            reason: None,
            logs: Vec::new(),
        }
    }
}

/// What a primary hive's first sector and physical length tell us without reading its hive bins.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrimaryProbe {
    NotRegistry,
    Clean {
        sequences: (u32, u32),
    },
    Dirty {
        sequences: (u32, u32),
    },
    Invalid {
        sequences: Option<(u32, u32)>,
        reason: ReplayReason,
    },
}

/// Inspects a file for a supported primary REGF base block without allocating.
///
/// Pass up to the first 512 bytes and the physical length of the entire file.
/// Transaction logs do not qualify as primary hives.
pub fn probe_primary(prefix: &[u8], file_len: usize) -> PrimaryProbe {
    inspect_primary(prefix, file_len).0
}

fn inspect_primary(prefix: &[u8], file_len: usize) -> (PrimaryProbe, Option<&HiveBaseBlockPrefix>) {
    if !prefix.starts_with(b"regf") || matches!(read_u32(prefix, 28), Some(1 | 2 | 6)) {
        return (PrimaryProbe::NotRegistry, None);
    }
    let sequences = read_u32(prefix, 4).zip(read_u32(prefix, 8));
    let invalid = |reason| (PrimaryProbe::Invalid { sequences, reason }, None);
    let Ok((header, _)) = HiveBaseBlockPrefix::ref_from_prefix(prefix) else {
        return invalid(ReplayReason::Truncated);
    };
    if header.file_type.get() != HiveFileTypes::Primary as u32 {
        return invalid(ReplayReason::Unsupported);
    }
    if let Err(reason) = validate_base_block(header) {
        return invalid(reason);
    }
    let Some(required_len) = full_hive_len(header.data_size.get() as usize) else {
        return invalid(ReplayReason::LimitExceeded);
    };
    if file_len < required_len {
        return invalid(ReplayReason::Truncated);
    }
    let sequences = header.sequences();
    let probe = if sequences.0 == sequences.1 {
        PrimaryProbe::Clean { sequences }
    } else if sequences.0.wrapping_sub(sequences.1) >= HALF_SEQUENCE_RANGE {
        return invalid(ReplayReason::Ambiguous);
    } else {
        PrimaryProbe::Dirty { sequences }
    };
    (probe, Some(header))
}

fn validate_base_block(header: &HiveBaseBlockPrefix) -> Result<(), ReplayReason> {
    if header.checksum.get() != header.calculated_checksum() {
        return Err(ReplayReason::InvalidChecksum);
    }
    if header.major_version.get() != 1
        || !(3..=6).contains(&header.minor_version.get())
        || header.file_format.get() != HiveFileFormats::Memory as u32
        || header.clustering_factor.get() != 1
    {
        return Err(ReplayReason::Unsupported);
    }
    let size = header.data_size.get() as usize;
    let root = header.root_cell_offset.get() as usize;
    if size == 0
        || size % BIN_ALIGNMENT != 0
        || root < BIN_HEADER_SIZE
        || root >= size
        || root % 8 != 0
    {
        return Err(ReplayReason::InvalidStructure);
    }
    Ok(())
}

fn full_hive_len(data_size: usize) -> Option<usize> {
    PRIMARY_BASE_BLOCK_SIZE.checked_add(data_size)
}

/// Replays one compatible chain over a dirty primary hive.
///
/// Log slots must be unique. Pass only logs whose evidence provenance matches the primary.
/// The result never borrows from or modifies the input buffers.
pub fn replay_hive(primary: &[u8], logs: &[HiveLog<'_>], limits: ReplayLimits) -> ReplayOutcome {
    let mut result = ReplayOutcome::new();
    if let Err(reason) = replay(primary, logs, limits, &mut result) {
        result.reason = Some(reason);
    }
    result
}

fn replay(
    primary_bytes: &[u8],
    inputs: &[HiveLog<'_>],
    limits: ReplayLimits,
    result: &mut ReplayOutcome,
) -> Result<(), ReplayReason> {
    let (probe, header) = inspect_primary(primary_bytes, primary_bytes.len());
    result.primary_sequences = match probe {
        PrimaryProbe::NotRegistry => return Err(ReplayReason::Unsupported),
        PrimaryProbe::Invalid { sequences, reason } => {
            result.primary_sequences = sequences;
            return Err(reason);
        }
        PrimaryProbe::Clean { sequences } | PrimaryProbe::Dirty { sequences } => Some(sequences),
    };
    if primary_bytes.len() > limits.max_hive_bytes || primary_bytes.len() > limits.max_input_bytes {
        return Err(ReplayReason::LimitExceeded);
    }
    // There are only three possible suffixes. Canonical order keeps diagnostics deterministic.
    let mut slots = [None; 3];
    for &input in inputs {
        if slots[input.slot as usize].replace(input).is_some() {
            return Err(ReplayReason::Ambiguous);
        }
    }
    result
        .logs
        .try_reserve_exact(inputs.len())
        .map_err(|_| ReplayReason::LimitExceeded)?;
    result.logs.extend(
        slots
            .iter()
            .flatten()
            .map(|input| LogDecision::new(input.slot)),
    );
    if matches!(probe, PrimaryProbe::Clean { .. }) {
        result.status = ReplayStatus::Clean;
        return Ok(());
    }
    let header = header.unwrap();
    let mut input_size = primary_bytes.len();
    for (input, decision) in slots.iter().flatten().zip(&mut result.logs) {
        if input.bytes.len() > limits.max_log_bytes {
            decision.reject(ReplayReason::LimitExceeded);
            return Err(ReplayReason::LimitExceeded);
        }
        input_size = input_size
            .checked_add(input.bytes.len())
            .ok_or(ReplayReason::LimitExceeded)?;
    }
    if input_size > limits.max_input_bytes {
        return Err(ReplayReason::LimitExceeded);
    }
    let mut headers = [None; 3];
    for (index, (input, decision)) in slots.iter().flatten().zip(&mut result.logs).enumerate() {
        match read_log_header(input.bytes, header, decision).and_then(|candidate| {
            if let Some((log_header, _)) = candidate {
                check_hive_size(log_header.data_size.get() as usize, limits)?;
            }
            Ok(candidate)
        }) {
            Ok(log_header) => headers[index] = log_header,
            Err(reason) => decision.reject(reason),
        }
    }
    let anchor = header.secondary_sequence_number.get();
    let has_modern_anchor = headers
        .iter()
        .zip(slots.iter().flatten())
        .any(|(candidate, input)| {
            candidate.is_some_and(|(log_header, format)| {
                format == LogFormat::Hvle
                    && log_header.primary_sequence_number.get() == anchor
                    && input.bytes[SECTOR_SIZE..].starts_with(b"HvLE")
            })
        });
    let mut ranges = Vec::new();
    let mut candidates = [None; 3];
    for (index, input) in slots.iter().flatten().enumerate() {
        let duplicate = slots
            .iter()
            .flatten()
            .take(index)
            .position(|earlier| earlier.bytes == input.bytes);
        if let Some(earlier) = duplicate {
            let mut decision = result.logs[earlier].clone();
            decision.slot = input.slot;
            decision.disposition = LogDisposition::Ignored;
            result.logs[index] = decision;
            if let Some(Candidate { slots, .. }) = &mut candidates[earlier] {
                *slots |= 1 << input.slot as u8;
            }
            continue;
        }
        let Some((log_header, format)) = headers[index] else {
            continue;
        };
        let decision = &mut result.logs[index];
        let payload = match format {
            LogFormat::Hvle => read_modern(
                input.bytes,
                header,
                log_header.primary_sequence_number.get(),
                has_modern_anchor,
                limits,
                decision,
                &mut ranges,
            )
            .map(|payload| payload.map(Payload::Modern)),
            LogFormat::Dirt => read_legacy(input.bytes, header, log_header, decision)
                .map(|payload| payload.map(Payload::Legacy)),
        };
        match payload {
            Ok(Some(payload)) => {
                candidates[index] = Some(Candidate {
                    slots: 1 << input.slot as u8,
                    payload,
                })
            }
            Ok(None) => {}
            Err(reason) => decision.reject(reason),
        }
    }
    let selected = match select(&candidates, &mut result.logs, header, limits) {
        Ok(selection) => selection,
        Err(reason) => {
            if reason == ReplayReason::Ambiguous {
                for (candidate, decision) in candidates.iter().zip(&mut result.logs) {
                    if candidate.is_some() && decision.reason != Some(ReplayReason::Stale) {
                        decision.reject(reason);
                    }
                }
            }
            return Err(reason);
        }
    };
    let mut coverage = GrowthCoverage::new(header.data_size.get() as usize, selected.data_size)?;
    let bin_end = full_hive_len(selected.data_size).ok_or(ReplayReason::LimitExceeded)?;
    if coverage.remaining != 0 {
        selected.pages(|offset, page| coverage.mark(offset, page.len()));
        if coverage.remaining != 0 {
            selected.reject(&mut result.logs, ReplayReason::InvalidStructure);
            return Err(ReplayReason::InvalidStructure);
        }
    }
    let len = primary_bytes.len().max(bin_end);
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| ReplayReason::LimitExceeded)?;
    bytes.extend_from_slice(primary_bytes);
    bytes.resize(len, 0);
    selected.pages(|offset, page| {
        let start = PRIMARY_BASE_BLOCK_SIZE + offset;
        bytes[start..start + page.len()].copy_from_slice(page);
    });

    let (base_block, _) = HiveBaseBlockPrefix::mut_from_prefix(&mut bytes).unwrap();
    base_block.primary_sequence_number.set(selected.sequence);
    base_block.secondary_sequence_number.set(selected.sequence);
    base_block.data_size.set(selected.data_size as u32);
    base_block.flags.set(selected.flags);
    base_block.checksum.set(base_block.calculated_checksum());
    let root = base_block.root_cell_offset.get() as usize;
    if !valid_recovered_hive(&bytes, bin_end, root) {
        selected.reject(&mut result.logs, ReplayReason::InvalidStructure);
        return Err(ReplayReason::InvalidStructure);
    }
    for index in selected.applied.into_iter().flatten() {
        result.logs[index].disposition = LogDisposition::Applied;
    }
    result.status = if selected.stop.is_some() {
        ReplayStatus::Partial
    } else {
        ReplayStatus::Recovered
    };
    result.entries_applied = selected.count;
    result.last_applied_sequence = Some(selected.last_applied);
    result.recovered_sequences = Some((selected.sequence, selected.sequence));
    result.reason = selected.stop;
    result.recovered = Some(bytes);
    Ok(())
}

#[derive(Clone, Copy)]
struct Candidate<'a> {
    slots: u8,
    payload: Payload<'a>,
}

impl Candidate<'_> {
    fn numbered(self) -> bool {
        self.slots & ((1 << LogSlot::Log1 as u8) | (1 << LogSlot::Log2 as u8)) != 0
    }

    fn numbered_index(self, decisions: &[LogDecision]) -> usize {
        decisions
            .iter()
            .position(|decision| {
                decision.slot != LogSlot::Log && self.slots & (1 << decision.slot as u8) != 0
            })
            .unwrap()
    }
}

#[derive(Clone, Copy)]
enum Payload<'a> {
    Modern(ModernLog<'a>),
    Legacy(LegacyLog<'a>),
}

#[derive(Clone, Copy)]
struct LegacyLog<'a> {
    bitmap: &'a [u8],
    pages: &'a [u8],
    sequence: u32,
    data_size: usize,
    flags: u32,
}

#[derive(Clone, Copy)]
struct ModernLog<'a> {
    bytes: &'a [u8],
    first: u32,
    count: usize,
    first_size: usize,
    last_size: usize,
    last_flags: u32,
    stop: Option<ReplayReason>,
}

impl<'a> ModernLog<'a> {
    fn last(self) -> u32 {
        self.first.wrapping_add(self.count as u32 - 1)
    }

    fn entries(self) -> impl Iterator<Item = &'a [u8]> {
        let mut bytes = self.bytes;
        core::iter::from_fn(move || {
            let size = read_u32(bytes, 4)? as usize;
            let (entry, rest) = bytes.split_at(size);
            bytes = rest;
            Some(entry)
        })
    }
}

// A difference of exactly half the sequence space has no defined order.
fn sequence_order(sequence: u32, expected: u32) -> Result<Ordering, ReplayReason> {
    match sequence.wrapping_sub(expected) {
        0 => Ok(Ordering::Equal),
        HALF_SEQUENCE_RANGE => Err(ReplayReason::Ambiguous),
        delta if delta < HALF_SEQUENCE_RANGE => Ok(Ordering::Greater),
        _ => Ok(Ordering::Less),
    }
}

fn read_log_header<'a>(
    bytes: &'a [u8],
    primary: &HiveBaseBlockPrefix,
    decision: &mut LogDecision,
) -> Result<Option<(&'a HiveBaseBlockPrefix, LogFormat)>, ReplayReason> {
    if bytes.is_empty() {
        decision.reason = Some(ReplayReason::NoLogs);
        return Ok(None);
    }
    let (header, _) =
        HiveBaseBlockPrefix::ref_from_prefix(bytes).map_err(|_| ReplayReason::Truncated)?;
    if &header.signature != b"regf" {
        return Err(ReplayReason::InvalidStructure);
    }
    let file_type = header.file_type.get();
    let format = match file_type {
        6 => LogFormat::Hvle,
        1 | 2 => LogFormat::Dirt,
        _ => return Err(ReplayReason::Unsupported),
    };
    decision.format = Some(format);
    validate_base_block(header)?;
    if header.minor_version != primary.minor_version
        || header.root_cell_offset != primary.root_cell_offset
        || (has_resource_manager_id(header)
            && has_resource_manager_id(primary)
            && header.resource_manager_id != primary.resource_manager_id)
    {
        return Err(ReplayReason::InvalidStructure);
    }
    let sequence = header.primary_sequence_number.get();
    decision.first_sequence = Some(sequence);
    if sequence != header.secondary_sequence_number.get() {
        return Err(ReplayReason::InvalidStructure);
    }
    Ok(Some((header, format)))
}

fn has_resource_manager_id(header: &HiveBaseBlockPrefix) -> bool {
    &header.guid_signature == b"rmtm" && header.resource_manager_id != [0; 16]
}

fn check_hive_size(data_size: usize, limits: ReplayLimits) -> Result<(), ReplayReason> {
    if full_hive_len(data_size).is_some_and(|len| len <= limits.max_hive_bytes) {
        return Ok(());
    }
    Err(ReplayReason::LimitExceeded)
}

fn read_modern<'a>(
    bytes: &'a [u8],
    primary: &HiveBaseBlockPrefix,
    first: u32,
    has_anchor: bool,
    limits: ReplayLimits,
    decision: &mut LogDecision,
    ranges: &mut Vec<(usize, usize)>,
) -> Result<Option<ModernLog<'a>>, ReplayReason> {
    let mut offset = SECTOR_SIZE;
    let mut expected = first;
    let mut count = 0;
    let mut first_size = 0;
    // Older candidates can still overlap the active chain, but their earlier entries may be smaller.
    let (_, anchor) = primary.sequences();
    let mut last_size = if sequence_order(first, anchor) == Ok(Ordering::Less) {
        // If even minimum-sized entries could not reach the anchor, no byte after the
        // base block can make the old log applicable or cause an overlap.
        if (bytes.len() - SECTOR_SIZE) / MIN_ENTRY_SIZE <= anchor.wrapping_sub(first) as usize {
            decision.reason = Some(ReplayReason::Stale);
            return Ok(None);
        }
        if !has_anchor {
            // Its first sequence cannot anchor replay, although its length allows an overlap.
            decision.offset = Some(SECTOR_SIZE);
            decision.sequence = Some(first);
            return Err(ReplayReason::MissingSequence);
        }
        0
    } else {
        primary.data_size.get() as usize
    };
    let mut last_flags = 0;
    let mut stop = None;
    while offset < bytes.len() {
        let tail = &bytes[offset..];
        if !tail.starts_with(b"HvLE") && tail.iter().all(|byte| *byte == 0) {
            break;
        }
        let mut scan = || -> Result<(u32, usize, &[u8]), ReplayReason> {
            let entry = valid_entry(tail, limits, ranges)?;
            let sequence = read_u32(entry, 12).unwrap();
            if sequence != expected {
                return if sequence_order(sequence, first)? == Ordering::Less {
                    Err(ReplayReason::Stale)
                } else {
                    Err(ReplayReason::MissingSequence)
                };
            }
            let size = read_u32(entry, 16).unwrap() as usize;
            if size < last_size {
                return Err(ReplayReason::Unsupported);
            }
            if has_anchor
                && (count >= limits.max_entries || count >= HALF_SEQUENCE_RANGE as usize - 1)
            {
                return Err(ReplayReason::LimitExceeded);
            }
            Ok((sequence, size, entry))
        };
        let (sequence, size, entry) = match scan() {
            Ok(entry) => entry,
            Err(reason) => {
                decision.offset = Some(offset);
                decision.sequence = if tail.starts_with(b"HvLE") {
                    read_u32(tail, 12).or(Some(expected))
                } else {
                    Some(expected)
                };
                if count == 0 && reason != ReplayReason::Stale {
                    return Err(reason);
                }
                if reason != ReplayReason::Stale {
                    decision.reason = Some(reason);
                    stop = Some(reason);
                } else if count == 0 {
                    decision.reason = Some(ReplayReason::Stale);
                }
                break;
            }
        };
        if !has_anchor {
            decision.last_sequence = Some(first);
            decision.offset = Some(SECTOR_SIZE);
            decision.sequence = Some(first);
            sequence_order(first, anchor)?;
            return Err(ReplayReason::MissingSequence);
        }
        if count == 0 {
            first_size = size;
        }
        last_size = size;
        last_flags = read_u32(entry, 8).unwrap();
        offset += entry.len();
        count += 1;
        expected = sequence.wrapping_add(1);
    }
    if count == 0 {
        decision.reason.get_or_insert(ReplayReason::NoLogs);
        return Ok(None);
    }
    let payload = ModernLog {
        bytes: &bytes[SECTOR_SIZE..offset],
        first,
        count,
        first_size,
        last_size,
        last_flags,
        stop,
    };
    decision.last_sequence = Some(payload.last());
    Ok(Some(payload))
}

fn valid_entry<'a>(
    bytes: &'a [u8],
    limits: ReplayLimits,
    ranges: &mut Vec<(usize, usize)>,
) -> Result<&'a [u8], ReplayReason> {
    if bytes.len() < ENTRY_HEADER_SIZE {
        return Err(ReplayReason::Truncated);
    }
    if !bytes.starts_with(b"HvLE") {
        return Err(ReplayReason::InvalidStructure);
    }
    let size = read_u32(bytes, 4).unwrap() as usize;
    if size < MIN_ENTRY_SIZE || size % SECTOR_SIZE != 0 {
        return Err(ReplayReason::InvalidStructure);
    }
    let entry = bytes.get(..size).ok_or(ReplayReason::Truncated)?;
    let hbins = read_u32(entry, 16).unwrap() as usize;
    if hbins == 0 || hbins % BIN_ALIGNMENT != 0 {
        return Err(ReplayReason::InvalidStructure);
    }
    check_hive_size(hbins, limits)?;
    let count = read_u32(entry, 20).unwrap() as usize;
    // Each dirty reference necessarily consumes 8 bytes of table and at least one sector.
    if count == 0 || count > (entry.len() - ENTRY_HEADER_SIZE) / (8 + SECTOR_SIZE) {
        return Err(ReplayReason::InvalidStructure);
    }
    if read_u64(entry, 32) != marvin32(&entry[..32])
        || read_u64(entry, 24) != marvin32(&entry[40..])
    {
        return Err(ReplayReason::InvalidEntryHash);
    }
    let refs = &entry[ENTRY_HEADER_SIZE..ENTRY_HEADER_SIZE + count * 8];
    let mut payload_remaining = entry.len() - ENTRY_HEADER_SIZE - refs.len();
    let mut ordered = true;
    let mut previous_end = 0;
    for (offset, size) in page_refs(refs) {
        if size == 0 || offset % SECTOR_SIZE != 0 || size % SECTOR_SIZE != 0 {
            return Err(ReplayReason::InvalidStructure);
        }
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= hbins)
            .ok_or(ReplayReason::InvalidStructure)?;
        payload_remaining = payload_remaining
            .checked_sub(size)
            .ok_or(ReplayReason::InvalidStructure)?;
        ordered &= previous_end <= offset;
        previous_end = end;
    }
    if !ordered {
        ranges.clear();
        ranges
            .try_reserve_exact(count)
            .map_err(|_| ReplayReason::LimitExceeded)?;
        ranges.extend(page_refs(refs).map(|(start, size)| (start, start + size)));
        ranges.sort_unstable();
        if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err(ReplayReason::InvalidStructure);
        }
    }
    Ok(entry)
}

fn page_refs(references: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    references.chunks_exact(8).map(|reference| {
        (
            read_u32(reference, 0).unwrap() as usize,
            read_u32(reference, 4).unwrap() as usize,
        )
    })
}

fn read_legacy<'a>(
    bytes: &'a [u8],
    primary: &HiveBaseBlockPrefix,
    header: &HiveBaseBlockPrefix,
    decision: &mut LogDecision,
) -> Result<Option<LegacyLog<'a>>, ReplayReason> {
    decision.offset = Some(SECTOR_SIZE);
    let signature = bytes
        .get(SECTOR_SIZE..SECTOR_SIZE + 4)
        .ok_or(ReplayReason::Truncated)?;
    if signature != b"DIRT" {
        return Err(ReplayReason::InvalidStructure);
    }
    let sequence = header.primary_sequence_number.get();
    decision.sequence = Some(sequence);
    let (observed, anchor) = primary.sequences();
    if observed != anchor.wrapping_add(1) {
        return Err(ReplayReason::MissingSequence);
    }
    // XP and Server 2003 also used type 1, so that type alone does not date a log.
    let modern_legacy = header.file_type.get() == HiveFileTypes::Log as u32 && sequence == observed;
    if sequence != anchor && !modern_legacy {
        return Err(match sequence_order(sequence, anchor)? {
            Ordering::Less => ReplayReason::Stale,
            _ => ReplayReason::MissingSequence,
        });
    }
    if header.timestamp != primary.timestamp {
        decision.reason = Some(ReplayReason::Stale);
        return Ok(None);
    }
    let data_size = header.data_size.get() as usize;
    if data_size < primary.data_size.get() as usize {
        return Err(ReplayReason::Unsupported);
    }
    let bitmap_end = SECTOR_SIZE + 4 + data_size / BIN_ALIGNMENT;
    let bitmap = bytes
        .get(SECTOR_SIZE + 4..bitmap_end)
        .ok_or(ReplayReason::Truncated)?;
    let pages_start = bitmap_end.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
    let page_count: usize = bitmap.iter().map(|byte| byte.count_ones() as usize).sum();
    if page_count == 0 {
        decision.reason = Some(ReplayReason::NoLogs);
        return Ok(None);
    }
    let pages_end = pages_start
        .checked_add(page_count * SECTOR_SIZE)
        .ok_or(ReplayReason::LimitExceeded)?;
    decision.offset = Some(pages_start);
    let pages = bytes
        .get(pages_start..pages_end)
        .ok_or(ReplayReason::Truncated)?;
    decision.last_sequence = Some(sequence);
    decision.offset = None;
    decision.sequence = None;
    Ok(Some(LegacyLog {
        bitmap,
        pages,
        sequence,
        data_size,
        flags: header.flags.get(),
    }))
}

#[derive(Clone, Copy)]
struct Selection<'a> {
    logs: [Option<Payload<'a>>; 2],
    applied: [Option<usize>; 2],
    data_size: usize,
    flags: u32,
    sequence: u32,
    last_applied: u32,
    count: usize,
    stop: Option<ReplayReason>,
}

impl Selection<'_> {
    fn reject(self, decisions: &mut [LogDecision], reason: ReplayReason) {
        for index in self.applied.into_iter().flatten() {
            decisions[index].reject(reason);
        }
    }

    fn pages(self, mut visit: impl FnMut(usize, &[u8])) {
        for log in self.logs.into_iter().flatten() {
            match log {
                Payload::Modern(log) => {
                    for entry in log.entries() {
                        let count = read_u32(entry, 20).unwrap() as usize;
                        let (references, mut payload) =
                            entry[ENTRY_HEADER_SIZE..].split_at(count * 8);
                        for (offset, size) in page_refs(references) {
                            let (page, rest) = payload.split_at(size);
                            visit(offset, page);
                            payload = rest;
                        }
                    }
                }
                Payload::Legacy(log) => {
                    let mut pages = log.pages.chunks_exact(SECTOR_SIZE);
                    for (index, &byte) in log.bitmap.iter().enumerate() {
                        let mut bits = byte;
                        while bits != 0 {
                            let bit = bits.trailing_zeros();
                            visit(
                                index * BIN_ALIGNMENT + bit as usize * SECTOR_SIZE,
                                pages.next().unwrap(),
                            );
                            bits &= bits - 1;
                        }
                    }
                }
            }
        }
    }
}

fn select<'a>(
    candidates: &[Option<Candidate<'a>>; 3],
    decisions: &mut [LogDecision],
    primary: &HiveBaseBlockPrefix,
    limits: ReplayLimits,
) -> Result<Selection<'a>, ReplayReason> {
    let (observed, anchor) = primary.sequences();
    if decisions
        .iter()
        .any(|log| log.reason == Some(ReplayReason::Ambiguous))
    {
        return Err(ReplayReason::Ambiguous);
    }
    let mut modern = None;
    let mut legacy = None;
    for (index, candidate) in candidates
        .iter()
        .enumerate()
        .filter_map(|(i, value)| value.map(|c| (i, c)))
    {
        match candidate.payload {
            Payload::Modern(log) => match sequence_order(log.first, anchor)? {
                Ordering::Equal => {
                    if modern.replace((index, candidate, log)).is_some() {
                        return Err(ReplayReason::Ambiguous);
                    }
                }
                Ordering::Less if sequence_order(log.last(), anchor)? == Ordering::Less => {
                    decisions[index].reason = Some(ReplayReason::Stale);
                }
                _ => {}
            },
            Payload::Legacy(log) => {
                if legacy.replace((index, log)).is_some() {
                    return Err(ReplayReason::Ambiguous);
                }
            }
        }
    }
    if let Some((_, head, standalone)) = modern {
        if !head.numbered() {
            // A standalone log cannot have a numbered continuation. A log starting after
            // its last accepted entry cannot overlap it either, including when a cap stopped scanning.
            for log in decisions.iter_mut() {
                if log.format == Some(LogFormat::Hvle)
                    && matches!(log.reason, None | Some(ReplayReason::LimitExceeded))
                    && log.first_sequence.is_some_and(|first| {
                        sequence_order(first, anchor) == Ok(Ordering::Greater)
                            && sequence_order(first, standalone.last()) == Ok(Ordering::Greater)
                    })
                {
                    log.disposition = LogDisposition::Ignored;
                    log.reason = Some(ReplayReason::MissingSequence);
                    log.offset = Some(SECTOR_SIZE);
                    log.sequence = log.first_sequence;
                }
            }
        }
    }
    // A cap can hide an active continuation or a competing chain.
    if decisions
        .iter()
        .any(|log| log.reason == Some(ReplayReason::LimitExceeded))
    {
        return Err(ReplayReason::LimitExceeded);
    }
    let modern = modern.map(|(index, candidate, log)| {
        select_modern(
            index, candidate, log, candidates, decisions, primary, limits,
        )
    });
    match (modern, legacy) {
        (Some(Ok(_)), Some(_)) | (Some(Err(ReplayReason::Ambiguous)), _) => {
            Err(ReplayReason::Ambiguous)
        }
        (Some(Err(ReplayReason::LimitExceeded)), _) => Err(ReplayReason::LimitExceeded),
        (Some(Ok(selection)), None) => Ok(selection),
        (_, Some((index, log))) if limits.max_entries != 0 => Ok(Selection {
            logs: [Some(Payload::Legacy(log)), None],
            applied: [Some(index), None],
            data_size: log.data_size,
            flags: log.flags,
            sequence: observed,
            last_applied: log.sequence,
            count: 1,
            stop: None,
        }),
        (_, Some(_)) => Err(ReplayReason::LimitExceeded),
        (Some(Err(reason)), None) => Err(reason),
        (None, None) => Err(no_anchor_reason(decisions, anchor)),
    }
}

fn no_anchor_reason(decisions: &mut [LogDecision], anchor: u32) -> ReplayReason {
    let mut anchor_failure = None;
    let mut future = false;
    let mut stale = false;
    let mut failure = None;
    for decision in decisions {
        if decision.disposition == LogDisposition::Rejected {
            if decision.first_sequence == Some(anchor) {
                anchor_failure = anchor_failure.or(decision.reason);
            }
            future |= decision.reason == Some(ReplayReason::MissingSequence);
            failure = failure.or(decision.reason);
        } else if decision.reason == Some(ReplayReason::Stale) {
            stale = true;
        } else if decision.format == Some(LogFormat::Hvle) && decision.last_sequence.is_some() {
            decision.reject(ReplayReason::MissingSequence);
            future = true;
        }
    }
    if let Some(reason) = anchor_failure {
        reason
    } else if future {
        ReplayReason::MissingSequence
    } else if let Some(reason) = failure {
        reason
    } else if stale {
        ReplayReason::Stale
    } else {
        ReplayReason::NoLogs
    }
}

fn select_modern<'a>(
    primary_index: usize,
    head: Candidate<'a>,
    first: ModernLog<'a>,
    candidates: &[Option<Candidate<'a>>; 3],
    decisions: &mut [LogDecision],
    primary: &HiveBaseBlockPrefix,
    limits: ReplayLimits,
) -> Result<Selection<'a>, ReplayReason> {
    let (observed, anchor) = primary.sequences();
    let mut next = None;
    let expected = first.last().wrapping_add(1);
    let mut stop = first.stop;
    for (index, candidate) in candidates.iter().enumerate() {
        let Some(Candidate {
            payload: Payload::Modern(log),
            ..
        }) = *candidate
        else {
            continue;
        };
        if index == primary_index || decisions[index].reason == Some(ReplayReason::Stale) {
            continue;
        }
        if divergent_overlap(first, log, anchor) {
            return Err(ReplayReason::Ambiguous);
        }
        let candidate = candidate.unwrap();
        if first.stop.is_none() && head.numbered() && candidate.numbered() {
            match sequence_order(log.first, expected)? {
                Ordering::Equal if log.first_size < first.last_size => {
                    decisions[index].reject(ReplayReason::Unsupported);
                    stop = Some(ReplayReason::Unsupported);
                }
                Ordering::Equal => next = Some((index, candidate, log)),
                Ordering::Greater => {
                    decisions[index].reject(ReplayReason::MissingSequence);
                    decisions[index].offset = Some(SECTOR_SIZE);
                    decisions[index].sequence = Some(log.first);
                    stop = Some(ReplayReason::MissingSequence);
                }
                Ordering::Less => {}
            }
        }
    }
    if stop == Some(ReplayReason::Ambiguous) {
        return Err(ReplayReason::Ambiguous);
    }
    let mut selection = Selection {
        logs: [Some(Payload::Modern(first)), None],
        applied: [Some(primary_index), None],
        data_size: first.last_size,
        flags: first.last_flags,
        sequence: first.last(),
        last_applied: first.last(),
        count: first.count,
        stop,
    };
    if let Some((index, tail, log)) = next {
        for (other_index, other) in candidates.iter().enumerate() {
            if other_index == primary_index || other_index == index {
                continue;
            }
            if let Some(Candidate {
                payload: Payload::Modern(other),
                ..
            }) = other
            {
                if divergent_overlap(log, *other, anchor) {
                    return Err(ReplayReason::Ambiguous);
                }
            }
        }
        selection.logs[1] = Some(Payload::Modern(log));
        selection.applied = [
            Some(head.numbered_index(decisions)),
            Some(tail.numbered_index(decisions)),
        ];
        selection.data_size = log.last_size;
        selection.flags = log.last_flags;
        selection.sequence = log.last();
        selection.last_applied = log.last();
        selection.count += log.count;
        selection.stop = log.stop;
    } else if stop.is_none() && head.numbered() {
        // If a valid peer base block begins at the exact handoff, report its first failed entry.
        for decision in decisions.iter().filter(|decision| {
            decision.slot != LogSlot::Log
                && decision.disposition == LogDisposition::Rejected
                && decision.format == Some(LogFormat::Hvle)
                && decision.first_sequence == Some(expected)
        }) {
            selection.stop = decision.reason;
        }
    }
    if selection.count > limits.max_entries || selection.count >= HALF_SEQUENCE_RANGE as usize {
        return Err(ReplayReason::LimitExceeded);
    }
    if let Some(reason @ (ReplayReason::Ambiguous | ReplayReason::Unsupported)) = selection.stop {
        selection.reject(decisions, reason);
        return Err(reason);
    }
    if sequence_order(selection.sequence, observed)? == Ordering::Less {
        let reason = selection.stop.unwrap_or(ReplayReason::MissingSequence);
        selection.reject(decisions, reason);
        return Err(reason);
    }
    selection.flags = (primary.flags.get() & !1) | (selection.flags & 1);
    Ok(selection)
}

fn divergent_overlap(first: ModernLog<'_>, second: ModernLog<'_>, anchor: u32) -> bool {
    let first_start = i64::from(first.first.wrapping_sub(anchor) as i32);
    let second_start = i64::from(second.first.wrapping_sub(anchor) as i32);
    let start = first_start.max(second_start);
    let end = (first_start + first.count as i64).min(second_start + second.count as i64);
    start < end
        && first
            .entries()
            .skip((start - first_start) as usize)
            .zip(second.entries().skip((start - second_start) as usize))
            .take((end - start) as usize)
            .any(|(left, right)| left != right)
}

struct GrowthCoverage {
    start: usize,
    remaining: usize,
    sectors: Vec<u64>,
}

impl GrowthCoverage {
    fn new(start: usize, end: usize) -> Result<Self, ReplayReason> {
        let remaining = (end - start) / SECTOR_SIZE;
        let mut sectors = Vec::new();
        let words = remaining.div_ceil(u64::BITS as usize);
        sectors
            .try_reserve_exact(words)
            .map_err(|_| ReplayReason::LimitExceeded)?;
        sectors.resize(words, 0);
        Ok(Self {
            start,
            remaining,
            sectors,
        })
    }

    fn mark(&mut self, offset: usize, size: usize) {
        if self.remaining == 0 || offset + size <= self.start {
            return;
        }
        let first = offset.saturating_sub(self.start) / SECTOR_SIZE;
        let end = (offset + size - self.start) / SECTOR_SIZE;
        for sector in first..end {
            let word = &mut self.sectors[sector / u64::BITS as usize];
            let bit = 1 << (sector % u64::BITS as usize);
            self.remaining -= usize::from(*word & bit == 0);
            *word |= bit;
        }
    }
}

fn valid_recovered_hive(bytes: &[u8], bin_end: usize, root_offset: usize) -> bool {
    let Ok(hive) = Hive::new(bytes) else {
        return false;
    };
    let mut bins = &bytes[PRIMARY_BASE_BLOCK_SIZE..bin_end];
    let mut offset = 0;
    let mut found_root = false;
    while !bins.is_empty() {
        if !bins.starts_with(b"hbin") || read_u32(bins, 4) != Some(offset as u32) {
            return false;
        }
        let size = read_u32(bins, 8).unwrap() as usize;
        if size == 0 || size % BIN_ALIGNMENT != 0 || size > bins.len() {
            return false;
        }
        if (offset..offset + size).contains(&root_offset) {
            found_root = valid_root_cell(&bins[..size], root_offset - offset);
        }
        bins = &bins[size..];
        offset += size;
    }
    found_root && hive.root_key_node().is_ok()
}

fn valid_root_cell(bin: &[u8], root_offset: usize) -> bool {
    let mut offset = BIN_HEADER_SIZE;
    while offset <= root_offset {
        let Some(size) = read_u32(bin, offset).map(|size| size as i32) else {
            return false;
        };
        let len = size.unsigned_abs() as usize;
        if len == 0 || len % 8 != 0 || len > bin.len() - offset {
            return false;
        }
        if offset == root_offset {
            return size < 0 && bin[offset + 4..offset + len].starts_with(b"nk");
        }
        offset += len;
    }
    false
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().unwrap(),
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn marvin32(bytes: &[u8]) -> u64 {
    fn mix(lo: &mut u32, hi: &mut u32, word: u32) {
        *lo = lo.wrapping_add(word);
        *hi ^= *lo;
        *lo = lo.rotate_left(20).wrapping_add(*hi);
        *hi = hi.rotate_left(9) ^ *lo;
        *lo = lo.rotate_left(27).wrapping_add(*hi);
        *hi = hi.rotate_left(19);
    }

    let mut lo = 0x7a4e55c5;
    let mut hi = 0x82ef4d88;
    let mut words = bytes.chunks_exact(4);
    for word in &mut words {
        mix(
            &mut lo,
            &mut hi,
            u32::from_le_bytes(word.try_into().unwrap()),
        );
    }
    // REGF only hashes aligned ranges. Match the reference YARP tail for other lengths.
    let tail = words
        .remainder()
        .last()
        .map_or(0x80, |last| 0x8000 | u32::from(*last));
    mix(&mut lo, &mut hi, tail);
    mix(&mut lo, &mut hi, 0);
    u64::from(hi) << 32 | u64::from(lo)
}

#[cfg(test)]
mod tests;
