use flate2::{write::ZlibEncoder, Compression, Decompress, FlushDecompress, Status};
use openssl::symm::{Cipher, Crypter, Mode};
use spica_protocol::{read_varint_slice, write_varint};
use std::io::{self, Write};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::Semaphore;

pub const MAX_FRAME: usize = 2_097_151;
const MAX_INFLATED: usize = 8 * 1024 * 1024;
const BLOCKING_THRESHOLD: usize = 32 * 1024;

pub fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn cipher(secret: &[u8; 16], mode: Mode) -> io::Result<Crypter> {
    let mut cipher = Crypter::new(Cipher::aes_128_cfb8(), mode, secret, Some(secret))
        .map_err(io::Error::other)?;
    cipher.pad(false);
    Ok(cipher)
}

fn crypt(cipher: &mut Crypter, input: &[u8], output: &mut [u8]) -> io::Result<()> {
    let written = cipher.update(input, output).map_err(io::Error::other)?;
    if written != input.len() {
        return Err(invalid("Unexpected AES/CFB8 output length"));
    }
    Ok(())
}

pub struct Reader<R> {
    input: BufReader<R>,
    pub cipher: Option<Crypter>,
}

impl<R: AsyncRead + Unpin> Reader<R> {
    pub fn new(input: R) -> Self {
        Self {
            input: BufReader::with_capacity(16 * 1024, input),
            cipher: None,
        }
    }

    // Backend frames are plaintext. Flush pending client writes before waiting on the next TCP read.
    pub fn complete_plain_frame_buffered(&self) -> bool {
        let pending = self.input.buffer();
        let mut len = 0;
        for (i, byte) in pending.iter().take(3).copied().enumerate() {
            len |= usize::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return len > 0 && pending.len() - (i + 1) >= len;
            }
        }
        false
    }

    pub async fn packet(
        &mut self,
        limit: usize,
        threshold: Option<usize>,
        workers: &Arc<Semaphore>,
    ) -> io::Result<Option<Vec<u8>>> {
        let mut len = 0;
        for i in 0..3 {
            let mut value = [0];
            if self.input.read(&mut value).await? == 0 {
                return if i == 0 {
                    Ok(None)
                } else {
                    Err(invalid("Truncated Minecraft frame length"))
                };
            }
            let mut byte = value[0];
            if let Some(cipher) = &mut self.cipher {
                let mut decoded = [0; 2];
                crypt(cipher, &value, &mut decoded)?;
                byte = decoded[0];
            }
            len |= usize::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 != 0 {
                continue;
            }
            if len == 0 || len > limit.min(MAX_FRAME) {
                return Err(invalid("Minecraft frame length out of bounds"));
            }
            let mut frame = vec![0; len];
            self.input.read_exact(&mut frame).await?;
            if let Some(cipher) = &mut self.cipher {
                let mut plain = vec![0; len + 1];
                crypt(cipher, &frame, &mut plain)?;
                plain.truncate(len);
                frame = plain;
            }
            return match threshold {
                None => Ok(Some(frame)),
                Some(threshold) => decompress(frame, threshold, workers).await.map(Some),
            };
        }
        Err(invalid("Minecraft wire length exceeds three bytes"))
    }
}

async fn decompress(
    frame: Vec<u8>,
    threshold: usize,
    workers: &Arc<Semaphore>,
) -> io::Result<Vec<u8>> {
    let (size, offset) = read_varint_slice(&frame)?;
    if size == 0 {
        if frame.len() == offset || frame.len() - offset >= threshold {
            return Err(invalid(
                "Invalid uncompressed packet in a compressed stream",
            ));
        }
        let mut body = frame;
        body.drain(..offset);
        return Ok(body);
    }
    let size = usize::try_from(size).map_err(|_| invalid("Negative inflated length"))?;
    if size < threshold || size > MAX_FRAME {
        return Err(invalid(
            "Inflated length outside configured threshold or size limit",
        ));
    }
    let decode = move || {
        let mut output = vec![0; size + 1];
        let mut decoder = Decompress::new(true);
        let input = &frame[offset..];
        let status = decoder
            .decompress(input, &mut output, FlushDecompress::Finish)
            .map_err(io::Error::other)?;
        if status != Status::StreamEnd
            || decoder.total_in() != input.len() as u64
            || decoder.total_out() != size as u64
        {
            return Err(invalid("Invalid zlib frame extent"));
        }
        output.truncate(size);
        Ok(output)
    };
    if size >= BLOCKING_THRESHOLD {
        blocking(workers, decode).await
    } else {
        decode()
    }
}

pub(super) async fn blocking<T: Send + 'static>(
    workers: &Arc<Semaphore>,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let permit = workers
        .clone()
        .acquire_owned()
        .await
        .map_err(io::Error::other)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(io::Error::other)?
}

pub struct Writer<W> {
    output: BufWriter<W>,
    frame: Vec<u8>,
    encrypted: Vec<u8>,
    pub cipher: Option<Crypter>,
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    pub fn new(output: W) -> Self {
        Self {
            output: BufWriter::with_capacity(32 * 1024, output),
            frame: Vec::new(),
            encrypted: Vec::new(),
            cipher: None,
        }
    }

    pub async fn packet(
        &mut self,
        body: Vec<u8>,
        threshold: Option<usize>,
        workers: &Arc<Semaphore>,
    ) -> io::Result<()> {
        self.queue(body, threshold, workers).await?;
        self.flush().await
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        self.output.flush().await
    }

    pub async fn queue(
        &mut self,
        body: Vec<u8>,
        threshold: Option<usize>,
        workers: &Arc<Semaphore>,
    ) -> io::Result<()> {
        if body.is_empty() || body.len() > MAX_INFLATED {
            return Err(invalid("Empty or oversized Minecraft packet"));
        }
        let declared = match threshold {
            Some(t) if body.len() >= t => Some(body.len() as i32),
            Some(_) => Some(0),
            None => None,
        };
        let body = if declared.is_some_and(|n| n > 0) {
            let size = body.len();
            let encode = move || {
                let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
                encoder.write_all(&body)?;
                encoder.finish()
            };
            if size >= BLOCKING_THRESHOLD {
                blocking(workers, encode).await?
            } else {
                encode()?
            }
        } else {
            body
        };
        let header = declared.map_or(0, |n| {
            (32 - (n as u32).leading_zeros()).max(1).div_ceil(7) as usize
        });
        let len = header + body.len();
        if len > MAX_FRAME {
            return Err(invalid("Encoded frame exceeds Minecraft wire limit"));
        }
        self.frame.clear();
        write_varint(&mut self.frame, len as i32);
        if let Some(n) = declared {
            write_varint(&mut self.frame, n);
        }
        self.frame.extend(body);
        if let Some(cipher) = &mut self.cipher {
            self.encrypted.resize(self.frame.len() + 1, 0);
            crypt(cipher, &self.frame, &mut self.encrypted)?;
            self.output
                .write_all(&self.encrypted[..self.frame.len()])
                .await
        } else {
            self.output.write_all(&self.frame).await
        }
    }
}

pub fn number(input: &mut &[u8]) -> io::Result<i32> {
    let (value, bytes) = read_varint_slice(input)?;
    *input = &input[bytes..];
    Ok(value)
}

pub fn bytes<'a>(input: &mut &'a [u8], max: usize) -> io::Result<&'a [u8]> {
    let len = usize::try_from(number(input)?).map_err(|_| invalid("Negative field length"))?;
    if len > max || len > input.len() {
        return Err(invalid("Minecraft field length outside limit"));
    }
    let (value, remaining) = input.split_at(len);
    *input = remaining;
    Ok(value)
}

pub fn string<'a>(input: &mut &'a [u8], max: usize) -> io::Result<&'a str> {
    std::str::from_utf8(bytes(input, max)?).map_err(io::Error::other)
}

pub fn put_bytes(packet: &mut Vec<u8>, value: &[u8]) {
    write_varint(packet, value.len() as i32);
    packet.extend_from_slice(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_trailing_zlib_and_excess_inflation() {
        let mut encoder = ZlibEncoder::new(vec![64], Compression::fast());
        encoder.write_all(&[9; 64]).unwrap();
        let valid = encoder.finish().unwrap();
        let workers = Arc::new(Semaphore::new(1));
        assert_eq!(
            decompress(valid.clone(), 32, &workers).await.unwrap(),
            [9; 64]
        );
        let mut extra = valid.clone();
        extra.push(0);
        assert!(decompress(extra, 32, &workers).await.is_err());
        let mut wrong = valid;
        wrong[0] = 63;
        assert!(decompress(wrong, 32, &workers).await.is_err());
    }
}
