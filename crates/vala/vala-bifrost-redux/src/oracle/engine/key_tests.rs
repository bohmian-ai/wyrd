use super::*;
use crate::oracle::engine::t1::{BlockSink, T1, T1Plan};
use crate::oracle::engine::{RecordDesc, SlotKind};
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::storage::dictionary::key::fp128_bytes;

struct SpyFallbackSource {
    entries: Vec<Vec<u8>>,
    scratch: Vec<u8>,
    decode_calls: usize,
    scratch_growths: usize,
}

impl SpyFallbackSource {
    fn new(entries: Vec<Vec<u8>>) -> Self {
        Self {
            entries,
            scratch: Vec::new(),
            decode_calls: 0,
            scratch_growths: 0,
        }
    }

    fn stage_bytes(&mut self, bytes: &[u8]) {
        let prev_cap = self.scratch.capacity();
        self.scratch.clear();
        self.scratch.extend_from_slice(bytes);
        if self.scratch.capacity() > prev_cap {
            self.scratch_growths += 1;
        }
    }
}

impl FallbackByteSource for SpyFallbackSource {
    fn bytes_equal(&mut self, lhs: u32, rhs: u32) -> DataFusionResult<bool> {
        self.decode_calls += 1;
        let eq = {
            let l = &self.entries[lhs as usize];
            let r = &self.entries[rhs as usize];
            l == r
        };
        let copy = self.entries[lhs as usize].clone();
        self.stage_bytes(&copy);
        Ok(eq)
    }
}

struct NoopSink;

impl BlockSink for NoopSink {
    fn flush_block(&mut self, _part: u32, _records: &[u64], _count: usize) -> DataFusionResult<()> {
        Ok(())
    }
}

#[test]
fn identity_uses_both_words_and_null_flags() {
    let mut spy = SpyFallbackSource::new(Vec::new());
    let lo = 0x1122_3344_5566_7788_u64;
    let a = ProbeKey::Fingerprinted {
        fp: [lo, 1],
        is_null: false,
    };
    let b = ProbeKey::Fingerprinted {
        fp: [lo, 2],
        is_null: false,
    };
    let empty = ProbeKey::Fingerprinted {
        fp: fp128_bytes(b""),
        is_null: false,
    };
    let null_k = ProbeKey::Fingerprinted {
        fp: [0, 0],
        is_null: true,
    };
    assert!(!probe_keys_equal(a, b, &mut spy).expect("cmp"));
    assert!(!probe_keys_equal(empty, null_k, &mut spy).expect("cmp"));
    assert!(probe_keys_equal(a, a, &mut spy).expect("cmp"));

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
    let cap_bits = t1.cap().trailing_zeros();
    let target_home = KeyImage::new(&[lo, 1, 0]).hash().home(cap_bits, 0);
    let mut hi_coll = 2_u64;
    while KeyImage::new(&[lo, hi_coll, 0]).hash().home(cap_bits, 0) != target_home {
        hi_coll += 1;
    }
    let mut sink = NoopSink;
    let ((), allocs) = count_thread_allocations(|| {
        t1.push(&[lo, 1, 0, 1], &mut sink).expect("push a");
        t1.push(&[lo, hi_coll, 0, 1], &mut sink).expect("push b");
        t1.push(&[0, 0, 1, 1], &mut sink).expect("push null");
        t1.push(&[0, 0, 0, 1], &mut sink).expect("push zero_fp");
    });
    assert_eq!(allocs, 0);
    assert_eq!(t1.len(), 4);
}

#[test]
fn fingerprint_probes_do_no_decode_scratch_or_allocation() {
    let mut spy =
        SpyFallbackSource::new(vec![b"alpha-long-key".to_vec(), b"beta-long-key".to_vec()]);
    let k1 = ProbeKey::Fingerprinted {
        fp: fp128_bytes(b"hit"),
        is_null: false,
    };
    let k2 = ProbeKey::Fingerprinted {
        fp: fp128_bytes(b"miss"),
        is_null: false,
    };
    let mut coll_hi = 1_u64;
    while (ProbeKey::Fingerprinted {
        fp: [k1.hash().bits(), coll_hi],
        is_null: false,
    })
    .hash()
    .home(8, 0)
        != k1.hash().home(8, 0)
    {
        coll_hi += 1;
    }
    let k_coll = ProbeKey::Fingerprinted {
        fp: [k1.hash().bits(), coll_hi],
        is_null: false,
    };
    assert_eq!(k_coll.hash().home(8, 0), k1.hash().home(8, 0));

    let ((), fp_allocs) = count_thread_allocations(|| {
        assert!(probe_keys_equal(k1, k1, &mut spy).expect("hit"));
        assert!(!probe_keys_equal(k1, k2, &mut spy).expect("miss"));
        assert!(!probe_keys_equal(k1, k_coll, &mut spy).expect("collision"));
    });
    assert_eq!(
        (spy.decode_calls, spy.scratch_growths, fp_allocs),
        (0, 0, 0)
    );

    let fb1 = ProbeKey::Fallback {
        route_hash: 0xdead_beef,
        byte_id: 0,
        is_null: false,
    };
    let fb2 = ProbeKey::Fallback {
        route_hash: 0xdead_beef,
        byte_id: 1,
        is_null: false,
    };
    let ((), fb_allocs) = count_thread_allocations(|| {
        assert!(!probe_keys_equal(fb1, fb2, &mut spy).expect("fallback diff"));
    });
    assert_eq!(spy.decode_calls, 1);
    assert_eq!(spy.scratch_growths, 1);
    assert!(fb_allocs > 0);
}

#[test]
fn fallback_collision_compares_exact_bytes() {
    let mut spy = SpyFallbackSource::new(vec![
        b"shared-prefix-AAAA".to_vec(),
        b"shared-prefix-BBBB".to_vec(),
        b"shared-prefix-AAAA".to_vec(),
    ]);
    let shared_route = 0x1234_5678_9abc_def0_u64;
    let k0 = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 0,
        is_null: false,
    };
    let k1 = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 1,
        is_null: false,
    };
    let k2 = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 2,
        is_null: false,
    };
    let k_null = ProbeKey::Fallback {
        route_hash: shared_route,
        byte_id: 0,
        is_null: true,
    };

    assert_eq!(k0.hash(), k1.hash());
    assert!(!probe_keys_equal(k0, k1, &mut spy).expect("diff suffix"));
    assert!(probe_keys_equal(k0, k2, &mut spy).expect("equal suffix"));
    assert!(!probe_keys_equal(k0, k_null, &mut spy).expect("null vs non-null"));
    assert_eq!(spy.decode_calls, 2);
}
