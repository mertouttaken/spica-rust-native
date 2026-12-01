use openssl::{
    encrypt::Encrypter,
    pkey::PKey,
    rsa::Padding,
    symm::{Cipher, Crypter, Mode},
};
use spica_protocol::{read_varint_slice, send_packet, write_varint};
use std::{
    io,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tokio::{
    io::{self as async_io, AsyncRead, AsyncWrite, BufReader, ReadBuf},
    net::TcpStream,
};

pub struct FixtureStream {
    stream: BufReader<TcpStream>,
    crypto: Option<(Crypter, Crypter)>,
    cleartext: Vec<u8>,
    pending: Vec<u8>,
    position: usize,
}

impl FixtureStream {
    pub fn new(stream: TcpStream) -> Self {
        Self {
            stream: BufReader::new(stream),
            crypto: None,
            cleartext: Vec::new(),
            pending: Vec::new(),
            position: 0,
        }
    }

    pub fn into_split(self) -> (async_io::ReadHalf<Self>, async_io::WriteHalf<Self>) {
        async_io::split(self)
    }

    pub async fn answer_key(&mut self, mut challenge: &[u8]) -> io::Result<()> {
        if self.crypto.is_some() || !self.stream.get_ref().peer_addr()?.ip().is_loopback() {
            return Err(io::Error::other(
                "Expected first key exchange on the loopback fixture",
            ));
        }
        let _server_id = field(&mut challenge, 80)?;
        let public =
            PKey::public_key_from_der(field(&mut challenge, 512)?).map_err(io::Error::other)?;
        let token = field(&mut challenge, 32)?;
        if challenge != [1] || token.len() != 4 {
            return Err(io::Error::other(
                "Unexpected fixture authentication request",
            ));
        }
        let mut secret = [0; 16];
        getrandom::getrandom(&mut secret)
            .map_err(|_| io::Error::other("OS randomness unavailable"))?;
        let mut rsa = Encrypter::new(&public).map_err(io::Error::other)?;
        rsa.set_rsa_padding(Padding::PKCS1)
            .map_err(io::Error::other)?;
        let mut reply = Vec::new();
        for field in [&secret[..], token] {
            let mut encrypted = vec![0; rsa.encrypt_len(field).map_err(io::Error::other)?];
            let len = rsa
                .encrypt(field, &mut encrypted)
                .map_err(io::Error::other)?;
            write_varint(&mut reply, len as i32);
            reply.extend_from_slice(&encrypted[..len]);
        }
        send_packet(self, 1, &reply, None).await?;
        self.crypto = Some((cfb8(&secret, Mode::Decrypt)?, cfb8(&secret, Mode::Encrypt)?));
        Ok(())
    }

    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.position < self.pending.len() {
            let written = ready!(
                Pin::new(self.stream.get_mut()).poll_write(cx, &self.pending[self.position..])
            )?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.position += written;
        }
        self.position = 0;
        self.pending.clear();
        Poll::Ready(Ok(()))
    }
}

fn field<'a>(input: &mut &'a [u8], max: usize) -> io::Result<&'a [u8]> {
    let (len, offset) = read_varint_slice(input)?;
    let size = usize::try_from(len).map_err(io::Error::other)?;
    if size > max || input.len() - offset < size {
        return Err(io::Error::other("Invalid key field"));
    }
    let (value, rest) = input[offset..].split_at(size);
    *input = rest;
    Ok(value)
}

fn cfb8(secret: &[u8; 16], mode: Mode) -> io::Result<Crypter> {
    let mut crypter = Crypter::new(Cipher::aes_128_cfb8(), mode, secret, Some(secret))
        .map_err(io::Error::other)?;
    crypter.pad(false);
    Ok(crypter)
}

fn crypt(crypter: &mut Crypter, input: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
    output.resize(input.len() + 1, 0);
    let count = crypter.update(input, output).map_err(io::Error::other)?;
    if count != input.len() {
        return Err(io::Error::other("Unexpected CFB8 output length"));
    }
    output.truncate(count);
    Ok(())
}

impl AsyncRead for FixtureStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let old = out.filled().len();
        ready!(Pin::new(&mut self.stream).poll_read(cx, out))?;
        let this = &mut *self;
        if let Some((decrypt, _)) = &mut this.crypto {
            let bytes = &mut out.filled_mut()[old..];
            if !bytes.is_empty() {
                crypt(decrypt, bytes, &mut this.cleartext)?;
                bytes.copy_from_slice(&this.cleartext);
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for FixtureStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.drain(cx))?;
        let this = &mut *self;
        if let Some((_, encrypt)) = &mut this.crypto {
            crypt(encrypt, input, &mut this.pending)?;
            Poll::Ready(Ok(input.len()))
        } else {
            Pin::new(this.stream.get_mut()).poll_write(cx, input)
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.drain(cx))?;
        Pin::new(self.stream.get_mut()).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.drain(cx))?;
        Pin::new(self.stream.get_mut()).poll_shutdown(cx)
    }
}
