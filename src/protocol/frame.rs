//! Length-delimited framing: a protobuf varint length, then the encoded `Frame`.

use crate::protocol::h3x::Frame;
use prost::Message;
use tokio::io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_VARINT_BYTES: usize = 10; // protobuf varint max for u64

/// Largest frame either side will read or write, in encoded bytes.
/// A peer that declares a longer frame gets an error before anything is allocated.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Largest single event the server accepts. Kept below `MAX_FRAME_BYTES` so an
/// accepted event always fits in an EventsBatch frame on the way back out.
pub const MAX_EVENT_BYTES: usize = MAX_FRAME_BYTES - 1024;

/// Byte budget for the events in one EventsBatch frame.
pub const MAX_BATCH_BYTES: usize = MAX_FRAME_BYTES - 512;

/// Most bytes one event adds to an EventsBatch beyond its stored encoding:
/// its field tag and length varint, plus the `delivery` field the server
/// sets when handing it out.
pub const PER_EVENT_OVERHEAD: usize = 12;

impl Frame {
    /// Read one frame. Returns `Ok(None)` on a clean end of stream before any
    /// byte of a new frame. Frames longer than `MAX_FRAME_BYTES` are rejected.
    pub async fn read_from<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Self>> {
        Self::read_from_with_limit(reader, MAX_FRAME_BYTES).await
    }

    /// Same as `read_from` with an explicit maximum frame size.
    pub async fn read_from_with_limit<R: AsyncRead + Unpin>(
        reader: &mut R,
        max_len: usize,
    ) -> io::Result<Option<Self>> {
        let Some(len) = read_varint_u64(reader).await? else {
            return Ok(None);
        };
        let len: usize = len
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "length too large"))?;

        if len > max_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frame too large: {len} > {max_len}"),
            ));
        }

        let mut msg = vec![0u8; len];
        reader.read_exact(&mut msg).await?;

        let frame = Frame::decode(&msg[..])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("decode: {e}")))?;
        Ok(Some(frame))
    }

    /// Write this frame. Frames longer than `MAX_FRAME_BYTES` are refused,
    /// since the peer would reject them.
    pub async fn write_to<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> io::Result<()> {
        let len = self.encoded_len();
        if len > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("frame too large to send: {len} > {MAX_FRAME_BYTES}"),
            ));
        }

        let mut buf = Vec::with_capacity(len + MAX_VARINT_BYTES);
        self.encode_length_delimited(&mut buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        writer.write_all(&buf).await?;
        writer.flush().await
    }
}

/// Read a protobuf varint. `Ok(None)` means end of stream before the first byte;
/// end of stream part-way through is an error.
async fn read_varint_u64<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<u64>> {
    let mut value: u64 = 0;

    for i in 0..MAX_VARINT_BYTES {
        let mut byte = [0u8; 1];
        if reader.read(&mut byte).await? == 0 {
            return if i == 0 {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof while reading varint",
                ))
            };
        }

        value |= ((byte[0] & 0x7F) as u64) << (7 * i);
        if byte[0] & 0x80 == 0 {
            return Ok(Some(value));
        }
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "varint too long",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::h3x::{Event, FrameType, frame};

    fn event_frame(data_len: usize) -> Frame {
        Frame::new(
            FrameType::Event,
            Some(frame::Payload::Event(Event {
                id: "e".into(),
                namespace: "ns".into(),
                data: vec![0u8; data_len],
                ..Default::default()
            })),
        )
    }

    #[tokio::test]
    async fn frames_round_trip_back_to_back() {
        let mut buf = Vec::new();
        event_frame(16).write_to(&mut buf).await.unwrap();
        event_frame(300).write_to(&mut buf).await.unwrap();

        let mut reader = buf.as_slice();
        assert_eq!(
            Frame::read_from(&mut reader).await.unwrap().unwrap(),
            event_frame(16)
        );
        assert_eq!(
            Frame::read_from(&mut reader).await.unwrap().unwrap(),
            event_frame(300)
        );
        assert!(Frame::read_from(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_declared_length_is_rejected_without_reading_the_body() {
        // Varint for 1 GiB, with no body behind it.
        let bytes = [0x80u8, 0x80, 0x80, 0x80, 0x04];
        let err = Frame::read_from(&mut bytes.as_slice()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn oversized_frame_is_not_written() {
        let mut buf = Vec::new();
        let err = event_frame(MAX_FRAME_BYTES)
            .write_to(&mut buf)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn truncated_frame_is_an_error_not_a_clean_end() {
        let mut buf = Vec::new();
        event_frame(64).write_to(&mut buf).await.unwrap();
        buf.truncate(buf.len() - 10);
        assert!(Frame::read_from(&mut buf.as_slice()).await.is_err());
    }

    #[tokio::test]
    async fn garbage_body_is_a_decode_error() {
        let bytes = [0x03u8, 0xFF, 0xFF, 0xFF];
        let err = Frame::read_from(&mut bytes.as_slice()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_maximum_size_event_fits_in_a_batch_frame() {
        use crate::protocol::h3x::EventsBatch;

        // Grow an event until its encoding is exactly the largest accepted.
        let mut event = Event {
            id: "e".into(),
            namespace: "ns".into(),
            data: vec![0u8; MAX_EVENT_BYTES - 64],
            ..Default::default()
        };
        while event.encoded_len() < MAX_EVENT_BYTES {
            event.data.push(0);
        }
        assert_eq!(event.encoded_len(), MAX_EVENT_BYTES);
        assert!(event.encoded_len() + PER_EVENT_OVERHEAD <= MAX_BATCH_BYTES);

        let batch = Frame::new(
            FrameType::EventsBatch,
            Some(frame::Payload::EventsBatch(EventsBatch {
                events: vec![event],
            })),
        );
        assert!(batch.encoded_len() <= MAX_FRAME_BYTES);
    }
}
