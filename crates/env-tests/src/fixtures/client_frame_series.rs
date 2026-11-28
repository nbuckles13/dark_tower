//! The client frame counters the export pipe must carry intact — names and
//! kind labels — as `tests/31_gc_telemetry.rs` posts them through GC and reads
//! them back from Prometheus.
//!
//! # One home: the SDK emitter
//!
//! These names and label values are DEFINED in
//! `packages/sdk-core/src/media/setup/mediaMetrics.ts` (the only file under
//! the SDK's `media/**` that may name a `dt_client_*` metric, and the home of
//! the wire-kind label projection). Env-tests are Rust and cannot import it,
//! so this module RESTATES them and the hermetic test below pins every
//! restated string to that file's source: a rename or a relabel on the SDK
//! side fails `cargo test -p env-tests --lib` before any cluster is needed.
//!
//! The SDK half — that the real handles emit under these names with these
//! labels, and that no emitter produces a frame series missing a kind label —
//! is `packages/sdk-core/src/media/setup/__tests__/mediaMetrics.test.ts`
//! ("the frame counters the export pipe carries").

use crate::fixtures::metric_hygiene::{CONTENT_KIND_MAIN, MEDIA_KIND_AUDIO};

/// The SDK's sent-frames counter, as exported (the `_total` suffix is part of
/// the emitted name; the pipe must not drop or double it).
pub const FRAMES_SENT: &str = "dt_client_media_frames_sent_total";

/// The SDK's received-frames counter (the denominator of
/// `MCMediaMissingKeyMaterial`).
pub const FRAMES_RECEIVED: &str = "dt_client_media_frames_received_total";

/// One published kind: the SDK's `MediaKind` member and the `(media_kind,
/// content_kind)` pair its projection yields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishedKind {
    /// The `MediaKind` enum member in `MEDIA_KIND_LABEL_PROJECTION`.
    pub wire: &'static str,
    /// The `media_kind` label value.
    pub media_kind: &'static str,
    /// The `content_kind` label value.
    pub content_kind: &'static str,
}

/// The kinds the SDK publishes today (microphone audio, camera video), with
/// the labels its projection gives each.
pub const PUBLISHED_KINDS: [PublishedKind; 2] = [
    PublishedKind {
        wire: "AUDIO",
        media_kind: MEDIA_KIND_AUDIO,
        content_kind: CONTENT_KIND_MAIN,
    },
    PublishedKind {
        wire: "VIDEO_CAMERA",
        media_kind: "video",
        content_kind: CONTENT_KIND_MAIN,
    },
];

/// The `(media_kind, content_kind)` the SDK source projects `MediaKind.<wire>`
/// to: the row `[MediaKind.<wire>]: { media_kind: '..', content_kind: '..' }`
/// of `MEDIA_KIND_LABEL_PROJECTION`.
///
/// # Errors
/// The row is missing, appears more than once, or is not of that exact shape.
pub fn sdk_projection_row(src: &str, wire: &str) -> Result<(String, String), String> {
    let key = format!("[MediaKind.{wire}]:");
    let mut rows = src.lines().filter(|l| l.trim_start().starts_with(&key));
    let row = rows
        .next()
        .ok_or_else(|| format!("no `{key}` row in MEDIA_KIND_LABEL_PROJECTION"))?;
    if rows.next().is_some() {
        return Err(format!("more than one `{key}` row"));
    }
    let quoted_after = |field: &str| -> Result<String, String> {
        let rest = row
            .split(&format!("{field}: '"))
            .nth(1)
            .ok_or_else(|| format!("`{key}` row has no `{field}: '<value>'`: {row}"))?;
        rest.split('\'')
            .next()
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("`{key}` row's `{field}` value is empty: {row}"))
    };
    Ok((quoted_after("media_kind")?, quoted_after("content_kind")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::alert_rules_loaded::SDK_MEDIA_METRICS_TS;

    fn sdk_source() -> String {
        let path = crate::repo_root().join(SDK_MEDIA_METRICS_TS);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("COULD-NOT-EVALUATE: cannot read {}: {e}", path.display()))
    }

    /// THE PIN: every string this module restates is what the SDK source says.
    #[test]
    fn the_restated_names_and_kind_labels_are_the_sdk_emitters() {
        let src = sdk_source();
        for name in [FRAMES_SENT, FRAMES_RECEIVED] {
            assert!(
                src.contains(&format!("'{name}'")),
                "{SDK_MEDIA_METRICS_TS} no longer emits `{name}` (no quoted literal): the SDK \
                 renamed it. Update this module WITH the SDK, never by loosening the pin."
            );
        }
        for kind in PUBLISHED_KINDS {
            let row = sdk_projection_row(&src, kind.wire)
                .unwrap_or_else(|e| panic!("COULD-NOT-EVALUATE: {SDK_MEDIA_METRICS_TS}: {e}"));
            assert_eq!(
                row,
                (kind.media_kind.to_string(), kind.content_kind.to_string()),
                "the SDK projects MediaKind.{} to different labels than this module restates",
                kind.wire
            );
        }
    }

    #[test]
    fn the_projection_reader_is_strict() {
        let good = "  [MediaKind.AUDIO]: { media_kind: 'audio', content_kind: 'main' },\n";
        assert_eq!(
            sdk_projection_row(good, "AUDIO"),
            Ok(("audio".into(), "main".into()))
        );
        assert!(sdk_projection_row(good, "VIDEO_CAMERA")
            .unwrap_err()
            .contains("no `[MediaKind.VIDEO_CAMERA]:` row"));
        assert!(sdk_projection_row(&format!("{good}{good}"), "AUDIO")
            .unwrap_err()
            .contains("more than one"));
        let relabelled = "[MediaKind.AUDIO]: { media_kind: 'audio' },\n";
        assert!(sdk_projection_row(relabelled, "AUDIO")
            .unwrap_err()
            .contains("content_kind"));
        let empty = "[MediaKind.AUDIO]: { media_kind: '', content_kind: 'main' },\n";
        assert!(sdk_projection_row(empty, "AUDIO")
            .unwrap_err()
            .contains("empty"));
    }
}
