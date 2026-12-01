use super::wire::{bytes, invalid, number, put_bytes};
use openssl::encrypt::Decrypter;
use openssl::hash::MessageDigest;
use openssl::memcmp;
use openssl::pkey::{PKey, Private};
use openssl::rsa::{Padding, Rsa};
use openssl::sha::Sha1;
use openssl::sign::Signer;
use reqwest::{redirect::Policy, Client, StatusCode};
use serde::Deserialize;
use spica_protocol::{write_mc_string, write_varint};
use std::io;
use std::net::IpAddr;
use std::time::Duration;

const SESSION_URL: &str = "https://sessionserver.mojang.com/session/minecraft/hasJoined";
const MAX_RESPONSE: usize = 64 * 1024;
pub const SECRET_ENV: &str = "SPICA_PROXY_FORWARDING_SECRET";

#[derive(Deserialize)]
struct SessionProfile {
    id: String,
    name: String,
    #[serde(default)]
    properties: Vec<Property>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Clone))]
struct Property {
    name: String,
    value: String,
    signature: Option<String>,
}

#[cfg_attr(test, derive(Clone))]
pub struct Profile {
    pub id: [u8; 16],
    pub name: String,
    properties: Vec<Property>,
}

pub struct Auth {
    key: PKey<Private>,
    public: Vec<u8>,
    http: Client,
    forwarding_secret: PKey<Private>,
    #[cfg(test)]
    fixture: Option<Profile>,
}

impl Auth {
    pub fn new(secret: &str) -> io::Result<Self> {
        // The default provider's EVP PKCS#1 v1.5 decryption requires implicit rejection.
        if openssl::version::number() < 0x3020_0000 {
            return Err(invalid("The online proxy requires OpenSSL 3.2 or newer"));
        }
        if !(32..=256).contains(&secret.len()) || !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid(
                "Set SPICA_PROXY_FORWARDING_SECRET to 32–256 visible ASCII characters",
            ));
        }
        let rsa = Rsa::generate(2048).map_err(io::Error::other)?;
        let key = PKey::from_rsa(rsa).map_err(io::Error::other)?;
        let public = key.public_key_to_der().map_err(io::Error::other)?;
        let http = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(io::Error::other)?;
        let forwarding_secret = PKey::hmac(secret.as_bytes()).map_err(io::Error::other)?;
        Ok(Self {
            key,
            public,
            http,
            forwarding_secret,
            #[cfg(test)]
            fixture: None,
        })
    }

    #[cfg(test)]
    pub fn with_fixture(mut self, name: &str, id: [u8; 16]) -> Self {
        self.fixture = Some(Profile {
            id,
            name: name.into(),
            properties: Vec::new(),
        });
        self
    }

    pub fn challenge(&self, token: &[u8; 4]) -> Vec<u8> {
        // Login Encryption Request: empty server ID, SPKI DER, verification token, authenticate.
        let mut packet = vec![1, 0];
        put_bytes(&mut packet, &self.public);
        put_bytes(&mut packet, token);
        packet.push(1);
        packet
    }

    pub fn open_challenge(&self, mut reply: &[u8], token: &[u8; 4]) -> io::Result<[u8; 16]> {
        let width = self.key.size();
        let failure = || invalid("Invalid encryption response");
        if number(&mut reply)? != 1 {
            return Err(failure());
        }
        let ciphertext = bytes(&mut reply, width)?;
        let proof = bytes(&mut reply, width)?;
        if !reply.is_empty() || ciphertext.len() != width || proof.len() != width {
            return Err(failure());
        }
        let mut decrypt = Decrypter::new(&self.key).map_err(io::Error::other)?;
        decrypt
            .set_rsa_padding(Padding::PKCS1)
            .map_err(io::Error::other)?;
        let mut secret = vec![0; width];
        let mut answer = vec![0; width];
        let secret_len = decrypt
            .decrypt(ciphertext, &mut secret)
            .map_err(|_| failure())?;
        let answer_len = decrypt.decrypt(proof, &mut answer).map_err(|_| failure())?;
        if answer_len != token.len()
            || !memcmp::eq(&answer[..token.len()], token)
            || secret_len != 16
        {
            return Err(failure());
        }
        secret[..secret_len].try_into().map_err(|_| failure())
    }

    pub async fn session(&self, name: &str, secret: &[u8; 16]) -> io::Result<Profile> {
        let mut digest = Sha1::new();
        digest.update(secret);
        digest.update(&self.public);
        let hash = java_hex(digest.finish());
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return if fixture.name == name {
                Ok(fixture.clone())
            } else {
                Err(invalid("Unknown test profile"))
            };
        }
        let mut response = self
            .http
            .get(SESSION_URL)
            .query(&[("username", name), ("serverId", &hash)])
            .send()
            .await
            .map_err(|_| io::Error::other("Mojang session service unavailable"))?;
        if response.status() != StatusCode::OK {
            return Err(invalid("Mojang did not authenticate the login"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| io::Error::other("Mojang session response interrupted"))?
        {
            if chunk.len() > MAX_RESPONSE - body.len() {
                return Err(invalid("Oversized Mojang profile"));
            }
            body.extend_from_slice(&chunk);
        }
        let profile: SessionProfile =
            serde_json::from_slice(&body).map_err(|_| invalid("Invalid Mojang profile"))?;
        if !valid_username(&profile.name)
            || !profile.name.eq_ignore_ascii_case(name)
            || profile.properties.len() > 32
            || profile.properties.iter().any(|p| {
                p.name.len() > 32767
                    || p.value.len() > 32767
                    || p.signature.as_ref().is_some_and(|s| s.len() > 32767)
            })
        {
            return Err(invalid("Unexpected Mojang profile data"));
        }
        Ok(Profile {
            id: uuid(&profile.id)?,
            name: profile.name,
            properties: profile.properties,
        })
    }

    pub fn forwarding(
        &self,
        transaction: i32,
        peer: IpAddr,
        profile: &Profile,
    ) -> io::Result<Vec<u8>> {
        // Modern forwarding v1: the normal 1.21.4 chat-session packets follow after login.
        let mut body = vec![1];
        write_mc_string(&mut body, &peer.to_string());
        body.extend_from_slice(&profile.id);
        write_mc_string(&mut body, &profile.name);
        write_varint(&mut body, profile.properties.len() as i32);
        for p in &profile.properties {
            write_mc_string(&mut body, &p.name);
            write_mc_string(&mut body, &p.value);
            body.push(u8::from(p.signature.is_some()));
            if let Some(signature) = &p.signature {
                write_mc_string(&mut body, signature);
            }
        }
        let mut signer = Signer::new(MessageDigest::sha256(), &self.forwarding_secret)
            .map_err(io::Error::other)?;
        signer.update(&body).map_err(io::Error::other)?;
        let mac = signer.sign_to_vec().map_err(io::Error::other)?;
        let mut answer = vec![2];
        write_varint(&mut answer, transaction);
        answer.push(1);
        answer.extend_from_slice(&mac);
        answer.extend_from_slice(&body);
        Ok(answer)
    }
}

pub fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 16
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn uuid(s: &str) -> io::Result<[u8; 16]> {
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("Invalid Mojang UUID"));
    }
    let mut bytes = [0; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(io::Error::other)?;
    }
    Ok(bytes)
}

fn java_hex(mut digest: [u8; 20]) -> String {
    let negative = digest[0] & 0x80 != 0;
    if negative {
        let mut carry = true;
        for byte in digest.iter_mut().rev() {
            (*byte, carry) = (!*byte).overflowing_add(u8::from(carry));
        }
    }
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let magnitude = hex.trim_start_matches('0');
    if magnitude.is_empty() {
        "0".into()
    } else if negative {
        format!("-{magnitude}")
    } else {
        magnitude.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::sha::sha1;

    #[test]
    fn session_hash_uses_java_signed_hex() {
        assert_eq!(
            java_hex(sha1(b"Notch")),
            "4ed1f46bbe04bc756bcb17c0c7ce3e4632f06a48"
        );
        assert_eq!(
            java_hex(sha1(b"jeb_")),
            "-7c9d5b0044c130109a5d7b5fb5c317c02b4e28c1"
        );
        assert_eq!(java_hex([0; 20]), "0");
    }
}
