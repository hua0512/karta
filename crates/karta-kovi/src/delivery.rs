//! Sends rendered outputs to the chat, in order.

use karta_core::message::{MessageOutput, RenderOutput, SegmentType};
use kovi_onebot::MsgEvent;

use crate::forward::{reply_bundle_plain_text_fallback, send_forward_bundle};
use crate::output::reply_output_awaited;

/// What became of the outputs sent so far.
#[derive(Default)]
pub(crate) struct Delivery {
    pub delivered_any: bool,
    /// Something is missing: an output was not delivered, or a notice says
    /// that an attachment failed.
    pub incomplete: bool,
}

impl Delivery {
    fn record(&mut self, delivered: bool) {
        self.delivered_any |= delivered;
        self.incomplete |= !delivered;
    }

    fn record_notices(&mut self, outputs: &[RenderOutput]) {
        self.incomplete |= outputs
            .iter()
            .flat_map(RenderOutput::messages)
            .flat_map(MessageOutput::iter)
            .any(|segment| segment.is_failure_notice);
    }

    /// Send every output by itself; a bundle becomes one merged forward.
    ///
    /// Each send is awaited, or a later one (e.g. a forward) could overtake
    /// the card.
    pub(crate) async fn send_each(
        &mut self,
        event: &MsgEvent,
        outputs: &[RenderOutput],
        need_upload: bool,
    ) {
        self.record_notices(outputs);
        for output in outputs {
            match output {
                RenderOutput::Message(message) => {
                    tracing::debug!(segments = message.segments.len(), "Replying");
                    self.record(reply_output_awaited(event, message, need_upload).await);
                }
                RenderOutput::Bundle(messages) => {
                    let report = send_forward_bundle(event, messages).await;
                    self.delivered_any |= report.sent_chunks > 0;
                    if !report.failed_messages.is_empty() {
                        self.send_as_plain_text(event, &report.failed_messages)
                            .await;
                    }
                }
            }
        }
    }

    /// Send everything a merged forward can hold as a single one, flattening
    /// bundles, and the rest by itself afterwards.
    pub(crate) async fn send_as_one_forward(
        &mut self,
        event: &MsgEvent,
        outputs: &[RenderOutput],
        need_upload: bool,
    ) {
        self.record_notices(outputs);
        let mut forwarded: Vec<MessageOutput> = Vec::new();
        let mut from_bundle: Vec<bool> = Vec::new();
        let mut standalone: Vec<&MessageOutput> = Vec::new();
        for output in outputs {
            for message in output.messages() {
                if must_send_standalone(message, need_upload) {
                    standalone.push(message);
                } else {
                    forwarded.push(message.clone());
                    from_bundle.push(matches!(output, RenderOutput::Bundle(_)));
                }
            }
        }

        if !forwarded.is_empty() {
            let report = send_forward_bundle(event, &forwarded).await;
            self.delivered_any |= report.sent_chunks > 0;
            if !report.failed_indices.is_empty() {
                tracing::warn!(
                    failed = report.failed_indices.len(),
                    "Aggregated forward chunks failed; retrying failed outputs"
                );
            }
            // Members of a bundle degrade to one text message; the others are
            // sent the way they would be without aggregation.
            for run in report
                .failed_indices
                .chunk_by(|a, b| from_bundle[*a] && from_bundle[*b])
            {
                if from_bundle[run[0]] {
                    let messages: Vec<_> = run.iter().map(|&i| forwarded[i].clone()).collect();
                    self.send_as_plain_text(event, &messages).await;
                } else {
                    let message = &forwarded[run[0]];
                    self.record(reply_output_awaited(event, message, need_upload).await);
                }
            }
        }

        for message in standalone {
            self.record(reply_output_awaited(event, message, need_upload).await);
        }
    }

    async fn send_as_plain_text(&mut self, event: &MsgEvent, messages: &[MessageOutput]) {
        tracing::warn!(
            failed = messages.len(),
            "Forward chunks failed; retrying as plain text"
        );
        self.record(reply_bundle_plain_text_fallback(event, messages).await);
    }
}

/// Whether a message must be delivered outside a QQ merged-forward node.
///
/// OneBot merged-forward (`MultiMsg`) nodes do not support `record` (audio)
/// segments, and `need_upload` explicitly requests file upload APIs for
/// standalone video/audio attachments.
fn must_send_standalone(message: &MessageOutput, need_upload: bool) -> bool {
    if message
        .segments
        .iter()
        .any(|segment| segment.segment_type == SegmentType::Audio)
    {
        return true;
    }
    need_upload
        && matches!(
            message.segments.as_slice(),
            [segment] if segment.segment_type == SegmentType::Video
        )
}
