//! Wire sequence state belongs to a direction, not to a local Stream handle.

use crate::chunk::chunk_payload_data::{ChunkPayloadData, MessageId};
use shared::error::{Error, Result};

#[derive(Debug, Default, Copy, Clone)]
pub(crate) struct TransmitStream {
    pub(crate) next_sequence: u16,
    active_message: Option<(MessageId, u16)>,
}

impl TransmitStream {
    /// Prepare a fragment's SSN on a copy, then commit it after the pending
    /// queue accepts the pop. Waiting messages have consumed no SSN yet.
    pub(crate) fn assign_sequence(&mut self, chunk: &ChunkPayloadData) -> Result<u16> {
        let id = chunk
            .message_id
            .ok_or_else(|| Error::OtherSctpErr("outbound DATA has no message identity".into()))?;
        let sequence = if chunk.beginning_fragment {
            if self.active_message.is_some() {
                return Err(Error::OtherSctpErr(
                    "message fragmentation is still active".into(),
                ));
            }
            let sequence = self.next_sequence;
            if !chunk.unordered {
                self.next_sequence = self.next_sequence.wrapping_add(1);
            }
            self.active_message = Some((id, sequence));
            sequence
        } else {
            match self.active_message {
                Some((active, sequence)) if active == id => sequence,
                _ => {
                    return Err(Error::OtherSctpErr(
                        "missing active message fragment".into(),
                    ));
                }
            }
        };
        if chunk.ending_fragment {
            self.active_message = None;
        }
        Ok(sequence)
    }

    /// RFC 6525 H4. A reset boundary follows all previously queued fragments.
    pub(crate) fn reset(&mut self) -> Result<()> {
        if self.active_message.is_some() {
            return Err(Error::OtherSctpErr(
                "reset crosses an active message".into(),
            ));
        }
        self.next_sequence = 0;
        Ok(())
    }

    pub(crate) fn abandon_tail(&mut self, id: MessageId) -> Result<u16> {
        let sequence = match self.active_message {
            Some((active, sequence)) if active == id => sequence,
            _ => return Err(Error::OtherSctpErr("missing active message tail".into())),
        };
        self.active_message = None;
        Ok(sequence)
    }
}
