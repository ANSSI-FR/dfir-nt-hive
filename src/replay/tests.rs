use super::*;

const FIXTURE: &[u8] = include_bytes!("../../testdata/testhive");
const DWORD_OFFSET: usize = 0x14cc;
const PAGE: usize = 0x1400;
const SIZE: u32 = 0x26000;
const TIMESTAMP: u64 = 123456;

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn checksum(bytes: &mut [u8]) {
    let checksum = bytes[..508].chunks_exact(4).fold(0, |sum, word| {
        sum ^ u32::from_le_bytes(word.try_into().unwrap())
    });
    put_u32(bytes, 508, checksum);
}

fn primary(first: u32, second: u32) -> Vec<u8> {
    let mut bytes = FIXTURE.to_vec();
    put_u32(&mut bytes, 4, first);
    put_u32(&mut bytes, 8, second);
    put_u64(&mut bytes, 12, TIMESTAMP);
    put_u32(&mut bytes, DWORD_OFFSET, 7);
    checksum(&mut bytes);
    bytes
}

fn log_header(kind: u32, sequence: u32) -> Vec<u8> {
    let mut bytes = primary(sequence, sequence);
    bytes.truncate(512);
    put_u32(&mut bytes, 28, kind);
    checksum(&mut bytes);
    bytes
}

fn hash_entry(entry: &mut [u8]) {
    let hash = marvin32(&entry[40..]);
    put_u64(entry, 24, hash);
    let hash = marvin32(&entry[..32]);
    put_u64(entry, 32, hash);
}

fn entry(sequence: u32, size: u32, pages: &[(u32, &[u8])]) -> Vec<u8> {
    let mut bytes = alloc::vec![0; 40 + pages.len() * 8];
    bytes[..4].copy_from_slice(b"HvLE");
    put_u32(&mut bytes, 12, sequence);
    put_u32(&mut bytes, 16, size);
    put_u32(&mut bytes, 20, pages.len() as u32);
    for (index, (offset, page)) in pages.iter().enumerate() {
        put_u32(&mut bytes, 40 + index * 8, *offset);
        put_u32(&mut bytes, 44 + index * 8, page.len() as u32);
        bytes.extend_from_slice(page);
    }
    let len = bytes.len().div_ceil(512) * 512;
    bytes.resize(len, 0);
    put_u32(&mut bytes, 4, len as u32);
    hash_entry(&mut bytes);
    bytes
}

fn value_entry(sequence: u32, value: u32) -> Vec<u8> {
    let mut page = FIXTURE[PAGE..PAGE + 512].to_vec();
    put_u32(&mut page, DWORD_OFFSET - PAGE, value);
    entry(sequence, SIZE, &[((PAGE - 4096) as u32, &page)])
}

fn modern(first: u32, entries: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = log_header(6, first);
    for entry in entries {
        bytes.extend_from_slice(entry);
    }
    bytes
}

fn log(slot: LogSlot, bytes: &[u8]) -> HiveLog<'_> {
    HiveLog { slot, bytes }
}

fn outcome(primary: &[u8], logs: &[HiveLog<'_>]) -> ReplayOutcome {
    replay_hive(primary, logs, ReplayLimits::default())
}

fn dword(hive: &[u8]) -> u64 {
    Hive::new(hive)
        .unwrap()
        .root_key_node()
        .unwrap()
        .subkey("data-test")
        .unwrap()
        .unwrap()
        .value("dword")
        .unwrap()
        .unwrap()
        .dword_data()
        .unwrap()
}

fn rejected(result: &ReplayOutcome, reason: ReplayReason) {
    assert_eq!(result.status, ReplayStatus::Unrecovered, "{result:?}");
    assert_eq!(result.reason, Some(reason), "{result:?}");
    assert!(result.recovered.is_none());
    assert_eq!(result.entries_applied, 0);
}

#[test]
fn recovers_reversed_dual_logs() {
    let primary = primary(101, 100);
    let log2 = modern(100, &[value_entry(100, 8)]);
    let log1 = modern(101, &[value_entry(101, 9), value_entry(102, 42)]);
    let logs = [log(LogSlot::Log2, &log2), log(LogSlot::Log1, &log1)];
    for input in [logs, [logs[1], logs[0]]] {
        let result = outcome(&primary, &input);
        assert_eq!(result.status, ReplayStatus::Recovered, "{result:?}");
        assert_eq!(result.recovered_sequences, Some((102, 102)));
        assert_eq!(result.entries_applied, 3);
        assert_eq!(dword(&result.recovered.unwrap()), 42);
    }
    assert_eq!(
        u32::from_le_bytes(primary[DWORD_OFFSET..DWORD_OFFSET + 4].try_into().unwrap()),
        7
    );
}

#[test]
fn handles_sequence_wrap() {
    let primary = primary(0, u32::MAX);
    let data = modern(u32::MAX, &[value_entry(u32::MAX, 8), value_entry(0, 42)]);
    let result = outcome(&primary, &[log(LogSlot::Log, &data)]);
    assert_eq!(result.status, ReplayStatus::Recovered);
    assert_eq!(result.recovered_sequences, Some((0, 0)));
    assert_eq!(dword(&result.recovered.unwrap()), 42);
}

#[test]
fn keeps_clean_and_missing_anchor_hives_original() {
    let clean = primary(100, 100);
    let dirty = primary(101, 100);
    let data = modern(100, &[value_entry(100, 42)]);
    let missing = modern(101, &[value_entry(101, 42)]);
    let result = outcome(&clean, &[log(LogSlot::Log, &data)]);
    assert_eq!(result.status, ReplayStatus::Clean);
    assert!(result.recovered.is_none());
    rejected(
        &outcome(&dirty, &[log(LogSlot::Log, &missing)]),
        ReplayReason::MissingSequence,
    );
    assert_eq!(
        probe_primary(&clean[..512], clean.len()),
        PrimaryProbe::Clean {
            sequences: (100, 100)
        }
    );
    assert_eq!(
        probe_primary(&dirty[..512], dirty.len()),
        PrimaryProbe::Dirty {
            sequences: (101, 100)
        }
    );
    assert_eq!(
        probe_primary(&data[..512], data.len()),
        PrimaryProbe::NotRegistry
    );
    let half = primary(100 + (1 << 31), 100);
    assert_eq!(
        probe_primary(&half[..512], half.len()),
        PrimaryProbe::Invalid {
            sequences: Some((100 + (1 << 31), 100)),
            reason: ReplayReason::Ambiguous
        }
    );
    assert_eq!(
        probe_primary(&dirty[..512], 4096),
        PrimaryProbe::Invalid {
            sequences: Some((101, 100)),
            reason: ReplayReason::Truncated
        }
    );
}

#[test]
fn marvin32_matches_yarp() {
    for (bytes, hash) in [
        (&b""[..], 0xb39efca403966e08),
        (&b"a"[..], 0x21a013c726f292f4),
        (&b"ab"[..], 0xd37a5eeec89a4932),
        (&b"abc"[..], 0xdfb3704a901259cd),
    ] {
        assert_eq!(marvin32(bytes), hash);
    }
    let complete = value_entry(102, 42);
    assert_eq!(
        &complete[24..40],
        &[
            0x92, 0x52, 0x54, 0x27, 0x94, 0xa6, 0x1c, 0x23, 0xee, 0xf1, 0x00, 0x1f, 0x00, 0x06,
            0x50, 0xad
        ]
    );
}

#[test]
fn reports_invalid_hash_and_truncated_tail() {
    let primary = primary(101, 100);
    let entries = [
        value_entry(100, 8),
        value_entry(101, 42),
        value_entry(102, 99),
    ];
    let tail = 512 + 2 * entries[0].len();
    let good = modern(100, &entries);
    for (at, reason) in [
        (tail + 50, ReplayReason::InvalidEntryHash),
        (tail + 32, ReplayReason::InvalidEntryHash),
        (tail + 300, ReplayReason::Truncated),
    ] {
        let mut data = good.clone();
        if reason == ReplayReason::Truncated {
            data.truncate(at);
        } else {
            data[at] ^= 0x80;
        }
        // A credible entry beyond corruption cannot be scanned into the prefix.
        if reason == ReplayReason::InvalidEntryHash {
            data.extend(value_entry(102, 99));
        }
        let result = outcome(&primary, &[log(LogSlot::Log, &data)]);
        assert_eq!(result.status, ReplayStatus::Partial, "{result:?}");
        assert_eq!(result.reason, Some(reason));
        assert_eq!(result.entries_applied, 2);
        assert_eq!(result.logs[0].offset, Some(tail));
        assert_eq!(result.logs[0].sequence, Some(102));
        assert_eq!(dword(&result.recovered.unwrap()), 42);
    }
    let data = &good[..512 + entries[0].len() + 300];
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, data)]),
        ReplayReason::Truncated,
    );
}

#[test]
fn rejects_overlapping_page_ranges_and_divergent_logs() {
    let primary = primary(101, 100);
    let page = &[0; 512];
    for last_offset in [0x400, SIZE] {
        let invalid = entry(100, SIZE, &[(0x400, page), (last_offset, page)]);
        let data = modern(100, &[invalid, value_entry(101, 42)]);
        rejected(
            &outcome(&primary, &[log(LogSlot::Log, &data)]),
            ReplayReason::InvalidStructure,
        );
    }
    let one = modern(100, &[value_entry(100, 8), value_entry(101, 42)]);
    let two = modern(101, &[value_entry(101, 43)]);
    rejected(
        &outcome(
            &primary,
            &[log(LogSlot::Log1, &one), log(LogSlot::Log2, &two)],
        ),
        ReplayReason::Ambiguous,
    );
    let result = outcome(
        &primary,
        &[log(LogSlot::Log, &one), log(LogSlot::Log2, &one)],
    );
    assert_eq!(result.status, ReplayStatus::Recovered);
    assert_eq!(result.entries_applied, 2);
    assert_eq!(
        result
            .logs
            .iter()
            .filter(|l| l.disposition == LogDisposition::Applied)
            .count(),
        1
    );
}

#[test]
fn bounds_growth_and_checks_hbin_layout() {
    let primary = primary(101, 100);
    let mut bin = alloc::vec![0; 4096];
    bin[..4].copy_from_slice(b"hbin");
    put_u32(&mut bin, 4, SIZE);
    put_u32(&mut bin, 8, 4096);
    put_u32(&mut bin, 32, 4096 - 32);
    let grew = SIZE + 4096;
    let first = value_entry(100, 42);
    let good = modern(100, &[first.clone(), entry(101, grew, &[(SIZE, &bin)])]);
    let result = outcome(&primary, &[log(LogSlot::Log, &good)]);
    assert_eq!(result.status, ReplayStatus::Recovered, "{result:?}");
    assert_eq!(result.recovered.unwrap().len(), primary.len() + 4096);
    let limits = ReplayLimits {
        max_hive_bytes: primary.len(),
        ..ReplayLimits::default()
    };
    rejected(
        &replay_hive(&primary, &[log(LogSlot::Log, &good)], limits),
        ReplayReason::LimitExceeded,
    );
    let limits = ReplayLimits {
        max_entries: 1,
        ..ReplayLimits::default()
    };
    rejected(
        &replay_hive(&primary, &[log(LogSlot::Log, &good)], limits),
        ReplayReason::LimitExceeded,
    );
    let missing = modern(
        100,
        &[first.clone(), entry(101, grew, &[(SIZE, &bin[..512])])],
    );
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &missing)]),
        ReplayReason::InvalidStructure,
    );
    let split = modern(
        100,
        &[
            entry(100, grew, &[(SIZE, &bin[..512])]),
            entry(101, grew, &[(SIZE + 512, &bin[512..])]),
        ],
    );
    assert_eq!(
        outcome(&primary, &[log(LogSlot::Log, &split)]).status,
        ReplayStatus::Recovered
    );
    put_u32(&mut bin, 8, 4097);
    let bad_bin = modern(100, &[first, entry(101, grew, &[(SIZE, &bin)])]);
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &bad_bin)]),
        ReplayReason::InvalidStructure,
    );
}

#[test]
fn checks_primary_checksum_and_log_rmid() {
    let mut primary = primary(101, 100);
    let mut data = modern(100, &[value_entry(100, 8), value_entry(101, 42)]);
    primary[508] ^= 1;
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &data)]),
        ReplayReason::InvalidChecksum,
    );
    primary[164..168].copy_from_slice(b"rmtm");
    data[164..168].copy_from_slice(b"rmtm");
    primary[112] = 1;
    data[112] = 2;
    checksum(&mut primary);
    checksum(&mut data);
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &data)]),
        ReplayReason::InvalidStructure,
    );
}

#[test]
fn handles_remnants_gaps_and_stale_logs() {
    let primary = primary(101, 100);
    let stale = modern(98, &[value_entry(98, 6), value_entry(99, 7)]);
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &stale)]),
        ReplayReason::Stale,
    );
    let ambiguous = modern(
        100u32.wrapping_add(1 << 31),
        &[value_entry(100u32.wrapping_add(1 << 31), 42)],
    );
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &ambiguous)]),
        ReplayReason::Ambiguous,
    );
    let one = modern(
        100,
        &[
            value_entry(100, 8),
            value_entry(101, 42),
            value_entry(98, 99),
        ],
    );
    let result = outcome(&primary, &[log(LogSlot::Log1, &one)]);
    assert_eq!(result.status, ReplayStatus::Recovered);
    assert_eq!(result.logs[0].offset, Some(2560));
    let future = modern(103, &[value_entry(103, 99)]);
    let result = outcome(
        &primary,
        &[log(LogSlot::Log1, &one), log(LogSlot::Log2, &future)],
    );
    assert_eq!(result.status, ReplayStatus::Partial);
    assert_eq!(result.reason, Some(ReplayReason::MissingSequence));
    assert_eq!(dword(&result.recovered.unwrap()), 42);
}

fn legacy(kind: u32, sequence: u32, timestamp: u64, value: u32) -> Vec<u8> {
    let mut bytes = log_header(kind, sequence);
    put_u64(&mut bytes, 12, timestamp);
    checksum(&mut bytes);
    bytes.extend_from_slice(b"DIRT");
    bytes.push(1 << ((PAGE - 4096) / 512));
    bytes.resize(1024, 0);
    bytes.extend_from_slice(&FIXTURE[PAGE..PAGE + 512]);
    put_u32(&mut bytes, 1024 + DWORD_OFFSET - PAGE, value);
    bytes
}

#[test]
fn dirt_recovers_synchronized_sequences_and_data() {
    let primary = primary(21, 20);
    for (kind, sequence) in [(1, 21), (1, 20), (2, 20)] {
        let data = legacy(kind, sequence, TIMESTAMP, 42);
        let result = outcome(&primary, &[log(LogSlot::Log, &data)]);
        assert_eq!(result.status, ReplayStatus::Recovered, "{result:?}");
        assert_eq!(result.recovered_sequences, Some((21, 21)));
        assert_eq!(result.last_applied_sequence, Some(sequence));
        assert_eq!(result.entries_applied, 1);
        assert_eq!(dword(&result.recovered.unwrap()), 42);
    }
}

#[test]
fn dirt_rejects_mismatches_and_truncation() {
    let primary = primary(21, 20);
    for timestamp in [TIMESTAMP - 1, TIMESTAMP + 1] {
        let data = legacy(1, 21, timestamp, 42);
        rejected(
            &outcome(&primary, &[log(LogSlot::Log, &data)]),
            ReplayReason::Stale,
        );
    }
    let mut data = legacy(1, 21, TIMESTAMP, 42);
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &data[..1535])]),
        ReplayReason::Truncated,
    );
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &data[..520])]),
        ReplayReason::Truncated,
    );
    put_u32(&mut data, 8, 20);
    checksum(&mut data);
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &data)]),
        ReplayReason::InvalidStructure,
    );
}

#[test]
fn dirt_rejects_competing_logs_and_formats() {
    let primary = primary(21, 20);
    let one = legacy(1, 21, TIMESTAMP, 42);
    let two = legacy(2, 20, TIMESTAMP, 43);
    let modern = modern(20, &[value_entry(20, 8), value_entry(21, 42)]);
    for competitor in [&two, &modern] {
        rejected(
            &outcome(
                &primary,
                &[log(LogSlot::Log1, &one), log(LogSlot::Log2, competitor)],
            ),
            ReplayReason::Ambiguous,
        );
    }
}

#[test]
fn no_anchor_does_not_scan_inactive_entries() {
    let primary = primary(101, 100);
    let future = modern(103, &[value_entry(103, 42), value_entry(104, 7)]);
    let limits = ReplayLimits {
        max_entries: 1,
        ..ReplayLimits::default()
    };
    let result = replay_hive(&primary, &[log(LogSlot::Log1, &future)], limits);
    rejected(&result, ReplayReason::MissingSequence);
    assert_eq!(result.logs[0].offset, Some(512));
    assert_eq!(result.logs[0].sequence, Some(103));
}

#[test]
fn rejects_active_shrink_and_unallocated_root() {
    let primary = primary(101, 100);
    let page = &FIXTURE[PAGE..PAGE + 512];
    let shrink = entry(102, SIZE - 4096, &[((PAGE - 4096) as u32, page)]);
    let data = modern(100, &[value_entry(100, 8), value_entry(101, 42), shrink]);
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &data)]),
        ReplayReason::Unsupported,
    );

    let mut root_page = FIXTURE[4096..4608].to_vec();
    let allocated = i32::from_le_bytes(root_page[32..36].try_into().unwrap());
    put_u32(&mut root_page, 32, allocated.unsigned_abs());
    let data = modern(
        100,
        &[value_entry(100, 42), entry(101, SIZE, &[(0, &root_page)])],
    );
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &data)]),
        ReplayReason::InvalidStructure,
    );
}

#[test]
fn distinguishes_stale_logs_from_logs_that_could_reach_the_anchor() {
    let primary = primary(101, 100);
    let stale = modern(99, &[value_entry(99, 42)]);
    let unanchored = modern(99, &[value_entry(99, 42), value_entry(100, 42)]);
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &stale)]),
        ReplayReason::Stale,
    );
    rejected(
        &outcome(&primary, &[log(LogSlot::Log, &unanchored)]),
        ReplayReason::MissingSequence,
    );
}

#[test]
fn standalone_anchor_ignores_limit_in_later_numbered_log() {
    let primary = primary(101, 100);
    let standalone = modern(100, &[value_entry(100, 8), value_entry(101, 42)]);
    let later = modern(
        103,
        &[
            value_entry(103, 99),
            value_entry(104, 99),
            value_entry(105, 99),
        ],
    );
    let limits = ReplayLimits {
        max_entries: 2,
        ..ReplayLimits::default()
    };
    let result = replay_hive(
        &primary,
        &[log(LogSlot::Log, &standalone), log(LogSlot::Log1, &later)],
        limits,
    );
    assert_eq!(result.status, ReplayStatus::Recovered, "{:?}", result.logs);
    assert_eq!(result.logs[1].reason, Some(ReplayReason::MissingSequence));
    assert_eq!(dword(&result.recovered.unwrap()), 42);
}
