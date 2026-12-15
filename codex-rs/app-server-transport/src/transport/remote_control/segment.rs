use super::protocol::ClientEnvelope;
use super::protocol::ClientEvent;
use super::protocol::ClientId;
use super::protocol::ServerEnvelope;
use super::protocol::ServerEvent;
use super::protocol::StreamId;
use crate::outgoing_message::OutgoingMessage;
use crate::transport::response_serialization_error;
use crate::transport::response_too_large_error;
use base64::DecodeSliceError;
use base64::Engine;
use codex_app_server_protocol::JSONRPCMessage;
use std::collections::HashMap;
use std::io;
use std::io::ErrorKind;
use std::io::Write;
use tokio::time::Instant;
use tracing::warn;

pub(super) const REMOTE_CONTROL_SEGMENT_TARGET_BYTES: usize = 100 * 1024;
pub(super) const REMOTE_CONTROL_SEGMENT_MAX_BYTES: usize = 150 * 1024;
pub(super) const REMOTE_CONTROL_REASSEMBLED_MAX_BYTES: usize = 100 * 1024 * 1024;
pub(super) const REMOTE_CONTROL_SEGMENT_COUNT_MAX: usize = 1024;
const REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_COUNT: usize = 128;

#[derive(Debug)]
struct ClientSegmentAssembly {
    stream_id: StreamId,
    metadata: ClientSegmentMetadata,
    raw: Vec<u8>,
    next_segment_id: usize,
    last_chunk_seen_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientSegmentMetadata {
    seq_id: u64,
    segment_count: usize,
    message_size_bytes: usize,
}

#[derive(Default)]
pub(super) struct ClientSegmentReassembler {
    assemblies: HashMap<ClientId, ClientSegmentAssembly>,
}

pub(super) enum ClientSegmentObservation {
    Forward(Box<ClientEnvelope>),
    Pending,
    Dropped,
}

impl ClientSegmentReassembler {
    pub(super) fn observe(&mut self, envelope: ClientEnvelope) -> ClientSegmentObservation {
        let ClientEvent::ClientMessageChunk {
            segment_id,
            segment_count,
            message_size_bytes,
            message_chunk_base64,
        } = &envelope.event
        else {
            return ClientSegmentObservation::Forward(Box::new(envelope));
        };
        let segment_id = *segment_id;
        let segment_count = *segment_count;
        let message_size_bytes = *message_size_bytes;

        let Some(metadata) = ClientSegmentMetadata::from_envelope(&envelope) else {
            warn!(
                client_id = envelope.client_id.0.as_str(),
                "dropping segmented remote-control client envelope without seq_id"
            );
            return ClientSegmentObservation::Dropped;
        };
        let Some(stream_id) = envelope.stream_id.clone() else {
            warn!(
                client_id = envelope.client_id.0.as_str(),
                "dropping segmented remote-control client envelope without stream_id"
            );
            return ClientSegmentObservation::Dropped;
        };
        if self.should_ignore_chunk(&envelope.client_id, &stream_id, metadata.seq_id, segment_id) {
            return ClientSegmentObservation::Dropped;
        }
        if segment_count == 0
            || segment_count > REMOTE_CONTROL_SEGMENT_COUNT_MAX
            || segment_id >= segment_count
            || message_size_bytes == 0
            || message_size_bytes > REMOTE_CONTROL_REASSEMBLED_MAX_BYTES
            || message_chunk_base64.is_empty()
        {
            warn!(
                client_id = envelope.client_id.0.as_str(),
                "dropping invalid segmented remote-control client envelope"
            );
            self.remove_assembly(&envelope.client_id, &stream_id);
            return ClientSegmentObservation::Dropped;
        }

        let now = Instant::now();
        match self.assemblies.get(&envelope.client_id) {
            Some(assembly) if assembly.stream_id != stream_id => {
                warn!(
                    client_id = envelope.client_id.0.as_str(),
                    "resetting segmented remote-control client envelope after stream change"
                );
                self.assemblies.insert(
                    envelope.client_id.clone(),
                    ClientSegmentAssembly {
                        stream_id: stream_id.clone(),
                        metadata: metadata.clone(),
                        raw: Vec::new(),
                        next_segment_id: 0,
                        last_chunk_seen_at: now,
                    },
                );
            }
            Some(_) => {}
            None => {
                self.evict_assemblies_if_full();
                self.assemblies.insert(
                    envelope.client_id.clone(),
                    ClientSegmentAssembly {
                        stream_id: stream_id.clone(),
                        metadata: metadata.clone(),
                        raw: Vec::new(),
                        next_segment_id: 0,
                        last_chunk_seen_at: now,
                    },
                );
            }
        }
        let result = {
            let Some(assembly) = self.assemblies.get_mut(&envelope.client_id) else {
                warn!(
                    client_id = envelope.client_id.0.as_str(),
                    "dropping segmented remote-control client envelope without assembly"
                );
                return ClientSegmentObservation::Dropped;
            };
            if metadata.seq_id < assembly.metadata.seq_id {
                AssemblyUpdate::Ignore
            } else if assembly.metadata != metadata {
                warn!(
                    client_id = envelope.client_id.0.as_str(),
                    "resetting segmented remote-control client envelope after metadata mismatch"
                );
                AssemblyUpdate::Drop
            } else if segment_id < assembly.next_segment_id {
                AssemblyUpdate::Pending
            } else if segment_id != assembly.next_segment_id {
                warn!(
                    client_id = envelope.client_id.0.as_str(),
                    "dropping out-of-order segmented remote-control client envelope"
                );
                AssemblyUpdate::Drop
            } else {
                assembly.last_chunk_seen_at = now;
                let chunk_start = assembly.raw.len();
                let decoded_chunk_len = base64::decoded_len_estimate(message_chunk_base64.len());
                let chunk_end = usize::min(
                    message_size_bytes,
                    chunk_start.saturating_add(decoded_chunk_len),
                );
                assembly.raw.resize(chunk_end, 0);
                match base64::engine::general_purpose::STANDARD.decode_slice(
                    message_chunk_base64.as_bytes(),
                    &mut assembly.raw[chunk_start..],
                ) {
                    Ok(decoded_chunk_len) => {
                        assembly.raw.truncate(chunk_start + decoded_chunk_len);
                        assembly.next_segment_id += 1;
                        if assembly.next_segment_id < segment_count {
                            AssemblyUpdate::Pending
                        } else if assembly.raw.len() != message_size_bytes {
                            warn!(
                                client_id = envelope.client_id.0.as_str(),
                                "dropping reassembled remote-control client envelope with mismatched size"
                            );
                            AssemblyUpdate::Drop
                        } else {
                            match serde_json::from_slice::<JSONRPCMessage>(&assembly.raw) {
                                Ok(message) => AssemblyUpdate::Complete(message),
                                Err(err) => {
                                    warn!(
                                        client_id = envelope.client_id.0.as_str(),
                                        "dropping invalid reassembled remote-control client envelope: {err}"
                                    );
                                    AssemblyUpdate::Drop
                                }
                            }
                        }
                    }
                    Err(DecodeSliceError::OutputSliceTooSmall) => {
                        warn!(
                            client_id = envelope.client_id.0.as_str(),
                            "dropping segmented remote-control client envelope after size overflow"
                        );
                        AssemblyUpdate::Drop
                    }
                    Err(err) => {
                        warn!(
                            client_id = envelope.client_id.0.as_str(),
                            "dropping segmented remote-control client envelope with invalid base64: {err}"
                        );
                        AssemblyUpdate::Drop
                    }
                }
            }
        };

        match result {
            AssemblyUpdate::Pending => ClientSegmentObservation::Pending,
            AssemblyUpdate::Ignore => ClientSegmentObservation::Dropped,
            AssemblyUpdate::Drop => {
                self.remove_assembly(&envelope.client_id, &stream_id);
                ClientSegmentObservation::Dropped
            }
            AssemblyUpdate::Complete(message) => {
                self.remove_assembly(&envelope.client_id, &stream_id);
                ClientSegmentObservation::Forward(Box::new(ClientEnvelope {
                    event: ClientEvent::ClientMessage { message },
                    ..envelope
                }))
            }
        }
    }

    pub(super) fn invalidate_stream(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        self.remove_assembly(client_id, stream_id);
    }

    pub(super) fn invalidate_client(&mut self, client_id: &ClientId) {
        self.assemblies.remove(client_id);
    }

    pub(super) fn should_ignore_chunk(
        &self,
        client_id: &ClientId,
        stream_id: &StreamId,
        seq_id: u64,
        segment_id: usize,
    ) -> bool {
        self.assemblies.get(client_id).is_some_and(|assembly| {
            assembly.stream_id == *stream_id
                && (seq_id < assembly.metadata.seq_id
                    || (seq_id == assembly.metadata.seq_id
                        && segment_id < assembly.next_segment_id))
        })
    }

    fn remove_assembly(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        if self
            .assemblies
            .get(client_id)
            .is_some_and(|assembly| &assembly.stream_id == stream_id)
        {
            self.assemblies.remove(client_id);
        }
    }

    fn evict_assemblies_if_full(&mut self) {
        while self.assemblies.len() >= REMOTE_CONTROL_SEGMENT_ASSEMBLY_MAX_COUNT {
            let Some(client_id) = self
                .assemblies
                .iter()
                .min_by_key(|(_, assembly)| assembly.last_chunk_seen_at)
                .map(|(client_id, _)| client_id.clone())
            else {
                return;
            };
            self.assemblies.remove(&client_id);
        }
    }
}

enum AssemblyUpdate {
    Pending,
    Ignore,
    Drop,
    Complete(JSONRPCMessage),
}

impl ClientSegmentMetadata {
    fn from_envelope(envelope: &ClientEnvelope) -> Option<Self> {
        let ClientEvent::ClientMessageChunk {
            segment_count,
            message_size_bytes,
            ..
        } = &envelope.event
        else {
            return None;
        };
        Some(Self {
            seq_id: envelope.seq_id?,
            segment_count: *segment_count,
            message_size_bytes: *message_size_bytes,
        })
    }
}

pub(super) fn split_server_envelope_for_transport(
    envelope: ServerEnvelope,
) -> io::Result<Vec<ServerEnvelope>> {
    split_server_message(envelope, REMOTE_CONTROL_REASSEMBLED_MAX_BYTES)
}

fn split_server_message(
    envelope: ServerEnvelope,
    reassembled_limit: usize,
) -> io::Result<Vec<ServerEnvelope>> {
    let mut envelope = envelope;
    let mut replaced = false;
    loop {
        let ServerEvent::ServerMessage { message } = &envelope.event else {
            return Ok(vec![envelope]);
        };
        let reply = match serialized_len(&envelope) {
            Ok(size) if size <= REMOTE_CONTROL_SEGMENT_MAX_BYTES => return Ok(vec![envelope]),
            Ok(frame_size) => {
                // Count a potentially oversized reply before allocating a
                // second copy of the entire payload just to reject it.
                let size = if frame_size > reassembled_limit {
                    serialized_len(message)?
                } else {
                    frame_size
                };
                let message_size_bytes = if size <= reassembled_limit {
                    let raw = serde_json::to_vec(message).map_err(io::Error::other)?;
                    if let Some(chunks) = plan_chunks(&envelope, raw.len())? {
                        let count = chunks.len();
                        return chunks
                            .into_iter()
                            .enumerate()
                            .map(|(id, range)| {
                                build_chunk_envelope(&envelope, id, count, raw.len(), &raw[range])
                            })
                            .collect();
                    }
                    raw.len()
                } else {
                    size
                };
                if replaced {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "remote-control error reply exceeds transport limits",
                    ));
                }
                let ServerEvent::ServerMessage { message } = envelope.event else {
                    unreachable!()
                };
                let request_id = match *message {
                    OutgoingMessage::Response(response) => response.id,
                    OutgoingMessage::Error(error) => error.id,
                    OutgoingMessage::AppServerNotification(_) | OutgoingMessage::Request(_) => {
                        warn!(
                            message_size_bytes,
                            "dropping oversized remote-control server message"
                        );
                        return Ok(Vec::new());
                    }
                };
                warn!(
                    message_size_bytes,
                    "answering oversized remote-control reply with an error"
                );
                let mut reply =
                    response_too_large_error(request_id, message_size_bytes, reassembled_limit);
                // A route can leave room for a short error but not the byte
                // counts. Its capacity also depends on the number of digits in
                // the message size, so there's no fixed limit to report when
                // only the route prevents delivery.
                if (message_size_bytes <= reassembled_limit
                    || frame_size - message_size_bytes + serialized_len(&reply)?
                        > REMOTE_CONTROL_SEGMENT_MAX_BYTES)
                    && let OutgoingMessage::Error(error) = &mut reply
                {
                    error.error.message = "too large".to_owned();
                }
                reply
            }
            Err(err) => {
                let OutgoingMessage::Response(response) = message.as_ref() else {
                    return Err(err);
                };
                response_serialization_error(response.id.clone(), err)
            }
        };
        // The original request ID and route can make even an error reply span
        // several frames. Apply the same limits to the substitute.
        envelope.event = ServerEvent::ServerMessage {
            message: Box::new(reply),
        };
        replaced = true;
    }
}

fn plan_chunks(
    envelope: &ServerEnvelope,
    size: usize,
) -> io::Result<Option<Vec<std::ops::Range<usize>>>> {
    // The route can take up most of the frame. Once we've counted the empty
    // frame, only the two decimal fields and base64 payload vary. Base64 needs
    // four unescaped JSON bytes per three input bytes.
    let empty = build_chunk_envelope(envelope, 0, 1, size, &[])?;
    let room = REMOTE_CONTROL_SEGMENT_MAX_BYTES.saturating_sub(serialized_len(&empty)?);
    let target = size.div_ceil(REMOTE_CONTROL_SEGMENT_TARGET_BYTES).max(2);
    for digits in 0..=REMOTE_CONTROL_SEGMENT_COUNT_MAX.ilog10() {
        let last = (10usize.pow(digits + 1) - 1).min(REMOTE_CONTROL_SEGMENT_COUNT_MAX);
        // A wider count takes a byte from _every_ frame. Recompute the capacity
        // for each width rather than serializing the same route and encoding
        // the entire message for every proposed split.
        let capacity = |id: usize| {
            let extra = digits + id.max(1).ilog10();
            room.saturating_sub(extra as usize) / 4 * 3
        };
        let mut total = 0;
        for count in 1..=last {
            total += capacity(count - 1);
            if count < target || total < size {
                continue;
            }
            // Fill the earliest frames first. The next frame can't hold more
            // than the current one.
            let mut end = size;
            let mut chunks = Vec::with_capacity(count);
            for id in (0..count).rev() {
                let start = end - capacity(id).min(end.div_ceil(id + 1));
                chunks.push(start..end);
                end = start;
            }
            chunks.reverse();
            return Ok(Some(chunks));
        }
    }
    Ok(None)
}

#[derive(Default)]
struct CountingWriter {
    len: usize,
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.len += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialized_len(value: &impl serde::Serialize) -> io::Result<usize> {
    let mut writer = CountingWriter::default();
    serde_json::to_writer(&mut writer, value).map_err(io::Error::other)?;
    Ok(writer.len)
}

fn build_chunk_envelope(
    envelope: &ServerEnvelope,
    segment_id: usize,
    segment_count: usize,
    message_size_bytes: usize,
    chunk: &[u8],
) -> io::Result<ServerEnvelope> {
    if segment_count > REMOTE_CONTROL_SEGMENT_COUNT_MAX {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "remote-control segment count exceeds maximum",
        ));
    }
    Ok(ServerEnvelope {
        event: ServerEvent::ServerMessageChunk {
            segment_id,
            segment_count,
            message_size_bytes,
            message_chunk_base64: base64::engine::general_purpose::STANDARD.encode(chunk),
        },
        client_id: envelope.client_id.clone(),
        stream_id: envelope.stream_id.clone(),
        seq_id: envelope.seq_id,
    })
}
