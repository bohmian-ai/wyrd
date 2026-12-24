use super::super::t1::{BlockSink, T1, T1Plan};
use super::super::{RecordDesc, SlotKind};
use crate::storage::dictionary::key::KeyHash;
use datafusion::error::Result as DataFusionResult;

/// Sink for tables that never flush.
struct NoopSink;

impl BlockSink for NoopSink {
    fn flush_block(&mut self, _part: u32, _records: &[u64], _count: usize) -> DataFusionResult<()> {
        Ok(())
    }
}

/// Keys that share a home slot stay apart when they differ only in the high
/// fingerprint word, or only in the NULL flag.
///
/// # Panics
///
/// Panics if two distinct key images merge.
#[test]
fn identity_uses_both_words_and_null_flags() {
    let desc = RecordDesc::try_new(3, 3, &[SlotKind::Count], Some(0), false).expect("desc");
    let mut storage = vec![0_u64; (2 << 20) / 8];
    let mut t1 = T1::try_open(
        &mut storage,
        &desc,
        T1Plan {
            partition_bits: Some(3),
            ..T1Plan::default()
        },
    )
    .expect("open");
    let lo = 0x1122_3344_5566_7788_u64;
    let cap_bits = t1.cap().trailing_zeros();
    let home = |hi: u64| KeyHash::of(&[lo, hi, 0]).home(cap_bits, 0);
    let twin = (2_u64..=u64::MAX)
        .find(|&hi| home(hi) == home(1))
        .expect("a second key with the same home slot");
    let mut sink = NoopSink;
    for key in [[lo, 1, 0], [lo, twin, 0], [0, 0, 1], [0, 0, 0]] {
        let record = [key[0], key[1], key[2], 1];
        t1.push(&record, &mut sink).expect("push");
        t1.push(&record, &mut sink).expect("push again");
    }
    assert_eq!(t1.len(), 4);
}
