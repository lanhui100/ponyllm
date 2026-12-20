//! HTTP/2 upload flow-control stall guard (modeled after magpie's `upstream_stall.go`).
//!
//! When sending a giant request body over HTTP/2, an upstream that answers PINGs
//! but stops sending `WINDOW_UPDATE` leaves `h2` stalled in `awaitFlowControl`
//! indefinitely. Because `hyper`/`h2` pulls the next chunk from the request body
//! stream only as flow-control window space becomes available, measuring gaps
//! between chunk pulls detects a stalled upload accurately without counting slow
//! upstream header/thinking wait once the body has been drained.

use bytes::Bytes;
use futures_util::stream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

/// Default maximum gap allowed between request-body chunk pulls while unsent
/// bytes remain. Matches magpie's `bodyStall = 90 * time.Second`.
pub const DEFAULT_UPLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(90);

/// Chunk size used when slicing large JSON request bodies for upload stall
/// monitoring. Bodies smaller than or equal to this threshold are sent as a
/// single buffer with zero streaming overhead.
pub const UPLOAD_STALL_CHUNK_BYTES: usize = 64 * 1024;

/// Watch handle paired with a chunked upload body stream.
#[derive(Clone, Debug)]
pub struct UploadStallWatch {
    finished: Arc<AtomicBool>,
    activity: Arc<Notify>,
}

impl UploadStallWatch {
    /// Wait until the upload stalls for `stall_timeout` with unsent bytes
    /// remaining. Once the body has been fully drained, this future stays
    /// pending so it never interferes with TTFB / thinking waits.
    pub async fn wait_for_stall(&self, stall_timeout: Duration) -> String {
        loop {
            if self.finished.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            let notified = self.activity.notified();
            match tokio::time::timeout(stall_timeout, notified).await {
                Ok(()) => continue,
                Err(_elapsed) => {
                    if self.finished.load(Ordering::Acquire) {
                        std::future::pending::<()>().await;
                    }
                    return format!(
                        "request body stalled: upstream stopped accepting data (flow-control window shut) after {:?}",
                        stall_timeout
                    );
                }
            }
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

/// Wrap serialized JSON request bytes into a `reqwest::Body` paired with an
/// optional [`UploadStallWatch`]. Only bodies larger than
/// [`UPLOAD_STALL_CHUNK_BYTES`] are streamed so small requests keep zero
/// overhead.
pub fn wrap_upload_body(bytes: Vec<u8>) -> (reqwest::Body, Option<UploadStallWatch>) {
    if bytes.len() <= UPLOAD_STALL_CHUNK_BYTES {
        return (reqwest::Body::from(bytes), None);
    }
    let finished = Arc::new(AtomicBool::new(false));
    let activity = Arc::new(Notify::new());
    let watch = UploadStallWatch {
        finished: Arc::clone(&finished),
        activity: Arc::clone(&activity),
    };
    let shared = Bytes::from(bytes);
    let body_stream = stream::unfold((shared, 0usize, finished, activity), |(buf, offset, fin, act)| async move {
        if offset >= buf.len() {
            fin.store(true, Ordering::Release);
            act.notify_one();
            return None;
        }
        let end = (offset + UPLOAD_STALL_CHUNK_BYTES).min(buf.len());
        let chunk = buf.slice(offset..end);
        if end >= buf.len() {
            fin.store(true, Ordering::Release);
        }
        act.notify_one();
        Some((Ok::<Bytes, std::convert::Infallible>(chunk), (buf, end, fin, act)))
    });
    (reqwest::Body::wrap_stream(body_stream), Some(watch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[test]
    fn test_small_body_skips_upload_watch() {
        let (_body, watch) = wrap_upload_body(vec![b'a'; 1024]);
        assert!(watch.is_none());
    }

    #[tokio::test]
    async fn test_upload_stall_trips_when_consumer_stops_pulling() {
        let data = vec![b'x'; UPLOAD_STALL_CHUNK_BYTES * 4];
        let finished = Arc::new(AtomicBool::new(false));
        let activity = Arc::new(Notify::new());
        let watch = UploadStallWatch {
            finished: Arc::clone(&finished),
            activity: Arc::clone(&activity),
        };
        let shared = Bytes::from(data);
        let mut s = Box::pin(stream::unfold(
            (shared, 0usize, finished, activity),
            |(buf, offset, fin, act)| async move {
                if offset >= buf.len() {
                    fin.store(true, Ordering::Release);
                    act.notify_one();
                    return None;
                }
                let end = (offset + UPLOAD_STALL_CHUNK_BYTES).min(buf.len());
                let chunk = buf.slice(offset..end);
                if end >= buf.len() {
                    fin.store(true, Ordering::Release);
                }
                act.notify_one();
                Some((chunk, (buf, end, fin, act)))
            },
        ));
        // Pull only the first chunk, then stall.
        assert!(s.next().await.is_some());
        let msg = watch.wait_for_stall(Duration::from_millis(50)).await;
        assert!(
            msg.contains("request body stalled"),
            "unexpected stall message: {msg}"
        );
    }

    #[tokio::test]
    async fn test_upload_stall_disarms_once_body_drained() {
        let data = vec![b'x'; UPLOAD_STALL_CHUNK_BYTES * 2];
        let finished = Arc::new(AtomicBool::new(false));
        let activity = Arc::new(Notify::new());
        let watch = UploadStallWatch {
            finished: Arc::clone(&finished),
            activity: Arc::clone(&activity),
        };
        let shared = Bytes::from(data);
        let mut s = Box::pin(stream::unfold(
            (shared, 0usize, finished, activity),
            |(buf, offset, fin, act)| async move {
                if offset >= buf.len() {
                    fin.store(true, Ordering::Release);
                    act.notify_one();
                    return None;
                }
                let end = (offset + UPLOAD_STALL_CHUNK_BYTES).min(buf.len());
                let chunk = buf.slice(offset..end);
                if end >= buf.len() {
                    fin.store(true, Ordering::Release);
                }
                act.notify_one();
                Some((chunk, (buf, end, fin, act)))
            },
        ));
        while s.next().await.is_some() {}
        assert!(watch.is_finished());
        let res = tokio::time::timeout(
            Duration::from_millis(80),
            watch.wait_for_stall(Duration::from_millis(30)),
        )
        .await;
        assert!(res.is_err(), "stall watch must stay pending after drain");
    }

    #[tokio::test]
    async fn test_upload_stall_resets_while_progressing() {
        let data = vec![b'x'; UPLOAD_STALL_CHUNK_BYTES * 3];
        let finished = Arc::new(AtomicBool::new(false));
        let activity = Arc::new(Notify::new());
        let watch = UploadStallWatch {
            finished: Arc::clone(&finished),
            activity: Arc::clone(&activity),
        };
        let shared = Bytes::from(data);
        let producer = tokio::spawn(async move {
            let mut s = Box::pin(stream::unfold(
                (shared, 0usize, finished, activity),
                |(buf, offset, fin, act)| async move {
                    if offset >= buf.len() {
                        fin.store(true, Ordering::Release);
                        act.notify_one();
                        return None;
                    }
                    let end = (offset + UPLOAD_STALL_CHUNK_BYTES).min(buf.len());
                    let chunk = buf.slice(offset..end);
                    if end >= buf.len() {
                        fin.store(true, Ordering::Release);
                    }
                    act.notify_one();
                    Some((chunk, (buf, end, fin, act)))
                },
            ));
            while s.next().await.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let res = tokio::time::timeout(
            Duration::from_millis(120),
            watch.wait_for_stall(Duration::from_millis(60)),
        )
        .await;
        producer.await.unwrap();
        assert!(res.is_err(), "progressing upload must not trip stall watch");
        assert!(watch.is_finished());
    }
}
