// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use futures_util::FutureExt;
use vortex::array::ExecutionCtx;
use vortex::array::IntoArray;
use vortex::array::buffer::BufferHandle;
use vortex::buffer::ByteBuffer;
use vortex::buffer::ByteBufferMut;
use vortex::error::VortexResult;
use vortex::error::vortex_err;

use vortex::io::session::RuntimeSession;
use vortex::io::session::RuntimeSessionExt;
use vortex::layout::segments::SegmentFuture;
use vortex::layout::segments::SegmentId;
use vortex::layout::segments::SegmentSink;
use vortex::layout::segments::SegmentSource;
use vortex::layout::sequence::SequenceId;
use vortex::layout::session::LayoutSession;
use vortex::session::VortexSession;

pub static SESSION: LazyLock<VortexSession> = LazyLock::new(|| new_session().with_tokio());

pub fn new_session() -> VortexSession {
    let session = VortexSession::empty()
        .with::<LayoutSession>()
        .with::<RuntimeSession>();
    vortex::functions::initialize(&session);
    session
}

/// Assert that `left` and `right` have the same dtype and length and equal scalars at every row.
#[track_caller]
pub fn assert_arrays_eq(
    left: &(impl IntoArray + Clone),
    right: &(impl IntoArray + Clone),
    ctx: &mut ExecutionCtx,
) {
    let (left, right) = (left.clone().into_array(), right.clone().into_array());
    assert_eq!(left.dtype(), right.dtype(), "arrays differ in dtype");
    assert_eq!(left.len(), right.len(), "arrays differ in length");
    for row in 0..left.len() {
        assert_eq!(
            left.execute_scalar(row, ctx).expect("left scalar"),
            right.execute_scalar(row, ctx).expect("right scalar"),
            "arrays differ at row {row}"
        );
    }
}

/// In-memory segments: a sink that keeps every written segment and a source that serves them.
#[derive(Default, Clone)]
pub struct TestSegments {
    segments: Arc<Mutex<Vec<ByteBuffer>>>,
}

impl SegmentSource for TestSegments {
    fn request(&self, id: SegmentId) -> SegmentFuture {
        let buffer = self
            .segments
            .lock()
            .expect("segments lock")
            .get(*id as usize)
            .cloned();
        async move {
            buffer
                .map(BufferHandle::new_host)
                .ok_or_else(|| vortex_err!("Segment not found"))
        }
        .boxed()
    }
}

#[async_trait]
impl SegmentSink for TestSegments {
    async fn write(
        &self,
        _sequence_id: SequenceId,
        buffers: Vec<ByteBuffer>,
    ) -> VortexResult<SegmentId> {
        let mut buffer = ByteBufferMut::empty();
        for segment in buffers {
            buffer.extend_from_slice(segment.as_ref());
        }
        let mut segments = self.segments.lock().expect("segments lock");
        let segment_id =
            SegmentId::from(u32::try_from(segments.len()).expect("segment count fits u32"));
        segments.push(buffer.freeze());
        Ok(segment_id)
    }
}

/// A [`SegmentSource`] that counts the segments requested from an inner source; clones share
/// the count.
#[derive(Clone)]
pub struct CountingSegmentSource {
    inner: Arc<dyn SegmentSource>,
    requests: Arc<AtomicUsize>,
}

impl CountingSegmentSource {
    /// Wraps `inner`, starting the count at zero.
    pub fn new(inner: Arc<dyn SegmentSource>) -> Self {
        Self {
            inner,
            requests: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// How many segments have been requested so far.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }
}

impl SegmentSource for CountingSegmentSource {
    fn request(&self, id: SegmentId) -> SegmentFuture {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.inner.request(id)
    }
}
