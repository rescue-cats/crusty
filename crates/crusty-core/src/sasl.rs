use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::AuthError;
use crate::wire::Message;

type HmacSha256 = Hmac<Sha256>;

const SASL_CHUNK_SIZE: usize = 400;
const MAX_SASL_INBOUND_BYTES: usize = 64 * 1024;
const MAX_SCRAM_ITERATIONS: u32 = 1_000_000;

/// SASL authentication configuration for a network connection.
#[derive(Clone, PartialEq, Eq)]
pub enum SaslConfig {
    Plain {
        authcid: String,
        authzid: Option<String>,
        password: String,
    },
    External {
        authzid: Option<String>,
    },
    ScramSha256 {
        username: String,
        password: String,
    },
}

impl std::fmt::Debug for SaslConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain {
                authcid, authzid, ..
            } => f
                .debug_struct("Plain")
                .field("authcid", authcid)
                .field("authzid", authzid)
                .field("password", &"<redacted>")
                .finish(),
            Self::External { authzid } => f
                .debug_struct("External")
                .field("authzid", authzid)
                .finish(),
            Self::ScramSha256 { username, .. } => f
                .debug_struct("ScramSha256")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
        }
    }
}

impl SaslConfig {
    /// Returns the IRCv3 SASL mechanism name.
    #[must_use]
    pub fn mechanism_name(&self) -> &'static str {
        match self {
            Self::Plain { .. } => "PLAIN",
            Self::External { .. } => "EXTERNAL",
            Self::ScramSha256 { .. } => "SCRAM-SHA-256",
        }
    }
}

/// Outcome of advancing the SASL state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaslStep {
    /// Send these `AUTHENTICATE` frames to the server.
    Send(Vec<Message>),
    /// SASL succeeded (`903` `RPL_SASLSUCCESS`).
    Succeeded { account: Option<String> },
    /// Waiting for additional server chunks (when server sent a 400-byte chunk).
    Wait,
}

#[derive(Debug, Clone)]
enum InternalState {
    Init,
    AwaitingPlainReady,
    AwaitingExternalReady,
    ScramAwaitingReady,
    ScramAwaitingServerFirst {
        client_nonce: String,
        client_first_bare: String,
    },
    ScramAwaitingServerFinal {
        expected_server_sig: Vec<u8>,
    },
    Done,
}

/// Pure state machine for IRCv3 SASL (`PLAIN`, `EXTERNAL`, `SCRAM-SHA-256`).
#[derive(Debug, Clone)]
pub struct SaslStateMachine {
    config: SaslConfig,
    state: InternalState,
    inbound_buf: String,
    logged_in_account: Option<String>,
    /// Optional fixed client nonce for deterministic RFC 7677 unit tests.
    fixed_nonce: Option<String>,
}

impl SaslStateMachine {
    #[must_use]
    pub fn new(config: SaslConfig) -> Self {
        Self {
            config,
            state: InternalState::Init,
            inbound_buf: String::new(),
            logged_in_account: None,
            fixed_nonce: None,
        }
    }

    /// Starts SASL negotiation by emitting `AUTHENTICATE <MECHANISM>`.
    pub fn start(&mut self) -> Message {
        self.state = match self.config {
            SaslConfig::Plain { .. } => InternalState::AwaitingPlainReady,
            SaslConfig::External { .. } => InternalState::AwaitingExternalReady,
            SaslConfig::ScramSha256 { .. } => InternalState::ScramAwaitingReady,
        };
        Message::new("AUTHENTICATE", vec![self.config.mechanism_name().into()])
    }

    /// Processes an inbound `AUTHENTICATE <payload>` message from the server.
    pub fn handle_authenticate(&mut self, chunk: &str) -> Result<SaslStep, AuthError> {
        if chunk == "+" {
            let assembled = std::mem::take(&mut self.inbound_buf);
            return self.process_challenge(&assembled);
        }

        if self.inbound_buf.len().saturating_add(chunk.len()) > MAX_SASL_INBOUND_BYTES {
            self.inbound_buf.clear();
            return Err(AuthError::InvalidChallenge(format!(
                "SASL challenge exceeded maximum size ({MAX_SASL_INBOUND_BYTES} bytes)"
            )));
        }
        self.inbound_buf.push_str(chunk);
        if chunk.len() == SASL_CHUNK_SIZE {
            // More chunks follow per IRCv3 SASL spec.
            return Ok(SaslStep::Wait);
        }

        let assembled = std::mem::take(&mut self.inbound_buf);
        self.process_challenge(&assembled)
    }

    /// Processes SASL numerics (`900`..`907`).
    pub fn handle_numeric(&mut self, code: u16, params: &[String]) -> Result<SaslStep, AuthError> {
        match code {
            // 900 RPL_LOGGEDIN: <nick> <nick>!<user>@<host> <account> :You are now logged in as ...
            900 => {
                if let Some(acct) = params.get(2) {
                    self.logged_in_account = Some(acct.clone());
                }
                Ok(SaslStep::Wait)
            }
            // 903 RPL_SASLSUCCESS
            903 => {
                self.state = InternalState::Done;
                Ok(SaslStep::Succeeded {
                    account: self.logged_in_account.clone(),
                })
            }
            // 902 ERR_NICKLOCKED, 904 ERR_SASLFAIL, 905 ERR_SASLTOOLONG, 906 ERR_SASLABORTED, 907 ERR_SASLALREADY
            902 | 904..=907 => {
                self.state = InternalState::Done;
                let msg = params
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "SASL authentication failed".into());
                Err(AuthError::SaslFailed {
                    numeric: code,
                    message: msg,
                })
            }
            _ => Ok(SaslStep::Wait),
        }
    }

    fn process_challenge(&mut self, b64_payload: &str) -> Result<SaslStep, AuthError> {
        match self.state.clone() {
            InternalState::AwaitingPlainReady => {
                let SaslConfig::Plain {
                    authcid,
                    authzid,
                    password,
                } = &self.config
                else {
                    unreachable!();
                };
                let mut payload = Vec::new();
                if let Some(z) = authzid {
                    payload.extend_from_slice(z.as_bytes());
                }
                payload.push(0);
                payload.extend_from_slice(authcid.as_bytes());
                payload.push(0);
                payload.extend_from_slice(password.as_bytes());

                self.state = InternalState::Done;
                Ok(SaslStep::Send(encode_sasl_chunks(&payload)))
            }
            InternalState::AwaitingExternalReady => {
                let SaslConfig::External { authzid } = &self.config else {
                    unreachable!();
                };
                self.state = InternalState::Done;
                let msgs = match authzid {
                    Some(z) if !z.is_empty() => encode_sasl_chunks(z.as_bytes()),
                    _ => vec![Message::new("AUTHENTICATE", vec!["+".into()])],
                };
                Ok(SaslStep::Send(msgs))
            }
            InternalState::ScramAwaitingReady => {
                let SaslConfig::ScramSha256 { username, .. } = &self.config else {
                    unreachable!();
                };
                let client_nonce = self.next_nonce();
                let escaped_user = scram_escape_username(username);
                let client_first_bare = format!("n={escaped_user},r={client_nonce}");
                let client_first_msg = format!("n,,{client_first_bare}");

                self.state = InternalState::ScramAwaitingServerFirst {
                    client_nonce,
                    client_first_bare,
                };
                Ok(SaslStep::Send(encode_sasl_chunks(
                    client_first_msg.as_bytes(),
                )))
            }
            InternalState::ScramAwaitingServerFirst {
                client_nonce,
                client_first_bare,
            } => {
                let SaslConfig::ScramSha256 { password, .. } = &self.config else {
                    unreachable!();
                };
                let raw = BASE64
                    .decode(b64_payload)
                    .map_err(|e| AuthError::Base64(e.to_string()))?;
                let server_first = String::from_utf8(raw)
                    .map_err(|e| AuthError::InvalidChallenge(e.to_string()))?;

                let (server_nonce, salt_b64, iterations) = parse_scram_server_first(&server_first)?;
                if !server_nonce.starts_with(&client_nonce)
                    || server_nonce.len() <= client_nonce.len()
                {
                    return Err(AuthError::InvalidChallenge(
                        "SCRAM server nonce must extend client nonce".into(),
                    ));
                }
                if iterations == 0 || iterations > MAX_SCRAM_ITERATIONS {
                    return Err(AuthError::InvalidChallenge(format!(
                        "SCRAM iteration count {iterations} out of allowed range (1..={MAX_SCRAM_ITERATIONS})"
                    )));
                }
                let salt = BASE64
                    .decode(salt_b64)
                    .map_err(|e| AuthError::Base64(e.to_string()))?;

                let mut salted_password = [0u8; 32];
                pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut salted_password);

                let client_key = hmac_sha256(&salted_password, b"Client Key");
                let stored_key = Sha256::digest(client_key);

                let client_final_without_proof = format!("c=biws,r={server_nonce}");
                let auth_message =
                    format!("{client_first_bare},{server_first},{client_final_without_proof}");

                let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
                let mut client_proof = [0u8; 32];
                for i in 0..32 {
                    client_proof[i] = client_key[i] ^ client_sig[i];
                }

                let server_key = hmac_sha256(&salted_password, b"Server Key");
                let expected_server_sig = hmac_sha256(&server_key, auth_message.as_bytes());

                let client_final = format!(
                    "{client_final_without_proof},p={}",
                    BASE64.encode(client_proof)
                );

                self.state = InternalState::ScramAwaitingServerFinal {
                    expected_server_sig: expected_server_sig.to_vec(),
                };
                Ok(SaslStep::Send(encode_sasl_chunks(client_final.as_bytes())))
            }
            InternalState::ScramAwaitingServerFinal {
                expected_server_sig,
            } => {
                let raw = BASE64
                    .decode(b64_payload)
                    .map_err(|e| AuthError::Base64(e.to_string()))?;
                let server_final = String::from_utf8(raw)
                    .map_err(|e| AuthError::InvalidChallenge(e.to_string()))?;

                let verifier_b64 = server_final
                    .split(',')
                    .find_map(|part| part.strip_prefix("v="))
                    .ok_or_else(|| {
                        AuthError::InvalidChallenge(format!(
                            "missing server signature in SCRAM server-final: {server_final}"
                        ))
                    })?;
                let server_sig = BASE64
                    .decode(verifier_b64)
                    .map_err(|e| AuthError::Base64(e.to_string()))?;

                if server_sig.ct_eq(&expected_server_sig).unwrap_u8() != 1 {
                    return Err(AuthError::InvalidChallenge(
                        "SCRAM server signature mismatch".into(),
                    ));
                }

                self.state = InternalState::Done;
                Ok(SaslStep::Send(vec![Message::new(
                    "AUTHENTICATE",
                    vec!["+".into()],
                )]))
            }
            InternalState::Init | InternalState::Done => Err(AuthError::InvalidChallenge(
                "unexpected AUTHENTICATE frame in current SASL state".into(),
            )),
        }
    }

    fn next_nonce(&self) -> String {
        if let Some(ref fixed) = self.fixed_nonce {
            return fixed.clone();
        }
        let mut bytes = [0u8; 18];
        rand::thread_rng().fill_bytes(&mut bytes);
        BASE64.encode(bytes)
    }
}

/// Base64-encodes a SASL payload and chunks it into <=400-byte `AUTHENTICATE` frames.
/// Appends a terminating `AUTHENTICATE +` if the encoded length is an exact multiple of 400.
#[must_use]
pub fn encode_sasl_chunks(payload: &[u8]) -> Vec<Message> {
    let encoded = BASE64.encode(payload);
    if encoded.is_empty() {
        return vec![Message::new("AUTHENTICATE", vec!["+".into()])];
    }

    let mut msgs = Vec::new();
    for chunk in encoded.as_bytes().chunks(SASL_CHUNK_SIZE) {
        let s = std::str::from_utf8(chunk).expect("base64 is valid ASCII");
        msgs.push(Message::new("AUTHENTICATE", vec![s.to_string()]));
    }
    if encoded.len() % SASL_CHUNK_SIZE == 0 {
        msgs.push(Message::new("AUTHENTICATE", vec!["+".into()]));
    }
    msgs
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn scram_escape_username(username: &str) -> String {
    username.replace('=', "=3D").replace(',', "=2C")
}

fn parse_scram_server_first(msg: &str) -> Result<(&str, &str, u32), AuthError> {
    let mut nonce = None;
    let mut salt = None;
    let mut iterations = None;

    for part in msg.split(',') {
        if let Some(v) = part.strip_prefix("r=") {
            nonce = Some(v);
        } else if let Some(v) = part.strip_prefix("s=") {
            salt = Some(v);
        } else if let Some(v) = part.strip_prefix("i=") {
            iterations = v.parse::<u32>().ok();
        }
    }

    match (nonce, salt, iterations) {
        (Some(r), Some(s), Some(i)) => Ok((r, s, i)),
        _ => Err(AuthError::InvalidChallenge(format!(
            "malformed SCRAM server-first message: {msg}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sasl_plain_and_400_byte_chunking() {
        let mut sm = SaslStateMachine::new(SaslConfig::Plain {
            authcid: "alice".into(),
            authzid: None,
            password: "secret".into(),
        });
        assert_eq!(sm.start().to_wire(), "AUTHENTICATE PLAIN\r\n");
        let step = sm.handle_authenticate("+").unwrap();
        assert_eq!(
            step,
            SaslStep::Send(vec![Message::new(
                "AUTHENTICATE",
                vec![BASE64.encode(b"\0alice\0secret")]
            )])
        );

        // Exact 400-byte base64 payload (300 raw bytes -> 400 base64 chars) needs trailing `+`
        let chunks = encode_sasl_chunks(&[b'a'; 300]);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].params[0].len(), 400);
        assert_eq!(chunks[1].params[0], "+");
    }

    #[test]
    fn sasl_external() {
        let mut sm = SaslStateMachine::new(SaslConfig::External { authzid: None });
        assert_eq!(sm.start().to_wire(), "AUTHENTICATE EXTERNAL\r\n");
        assert_eq!(
            sm.handle_authenticate("+").unwrap(),
            SaslStep::Send(vec![Message::new("AUTHENTICATE", vec!["+".into()])])
        );
    }

    #[test]
    fn sasl_scram_sha256_rfc7677_vector() {
        // RFC 7677 Section 3 test vector
        let mut sm = SaslStateMachine::new(SaslConfig::ScramSha256 {
            username: "user".into(),
            password: "pencil".into(),
        });
        sm.fixed_nonce = Some("rOprNGfwEbeRWgbNEkqO".into());

        assert_eq!(sm.start().to_wire(), "AUTHENTICATE SCRAM-SHA-256\r\n");

        let client_first_step = sm.handle_authenticate("+").unwrap();
        let SaslStep::Send(msgs) = client_first_step else {
            panic!("expected client-first");
        };
        assert_eq!(
            String::from_utf8(BASE64.decode(&msgs[0].params[0]).unwrap()).unwrap(),
            "n,,n=user,r=rOprNGfwEbeRWgbNEkqO"
        );

        let server_first =
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        let client_final_step = sm
            .handle_authenticate(&BASE64.encode(server_first))
            .unwrap();
        let SaslStep::Send(msgs) = client_final_step else {
            panic!("expected client-final");
        };
        assert_eq!(
            String::from_utf8(BASE64.decode(&msgs[0].params[0]).unwrap()).unwrap(),
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );

        let server_final = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";
        let done_step = sm
            .handle_authenticate(&BASE64.encode(server_final))
            .unwrap();
        assert_eq!(
            done_step,
            SaslStep::Send(vec![Message::new("AUTHENTICATE", vec!["+".into()])])
        );
    }

    #[test]
    fn sasl_scram_rejects_bad_server_signature() {
        let mut sm = SaslStateMachine::new(SaslConfig::ScramSha256 {
            username: "user".into(),
            password: "pencil".into(),
        });
        sm.fixed_nonce = Some("rOprNGfwEbeRWgbNEkqO".into());
        sm.start();
        sm.handle_authenticate("+").unwrap();
        let server_first =
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        sm.handle_authenticate(&BASE64.encode(server_first))
            .unwrap();

        let bad_final = "v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let err = sm
            .handle_authenticate(&BASE64.encode(bad_final))
            .unwrap_err();
        assert!(err.is_fatal());
    }

    #[test]
    fn sasl_bounds_scram_iterations_nonce_inbound_buf_and_redacts_debug() {
        let cfg = SaslConfig::ScramSha256 {
            username: "user".into(),
            password: "supersecretpassword".into(),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("supersecretpassword"));
        assert!(dbg.contains("<redacted>"));

        let mut sm = SaslStateMachine::new(cfg.clone());
        sm.fixed_nonce = Some("clientnonce".into());
        sm.start();
        sm.handle_authenticate("+").unwrap();

        // Excessive PBKDF2 iterations must be rejected
        let huge_iter = "r=clientnonceEXT,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4000000000";
        assert!(sm.handle_authenticate(&BASE64.encode(huge_iter)).is_err());

        // Server nonce that doesn't extend client nonce must be rejected
        let mut sm2 = SaslStateMachine::new(cfg.clone());
        sm2.fixed_nonce = Some("clientnonce".into());
        sm2.start();
        sm2.handle_authenticate("+").unwrap();
        let same_nonce = "r=clientnonce,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        assert!(sm2.handle_authenticate(&BASE64.encode(same_nonce)).is_err());

        // 902 ERR_NICKLOCKED must fail SASL
        let mut sm3 = SaslStateMachine::new(cfg.clone());
        sm3.start();
        assert!(sm3
            .handle_numeric(902, &["nick".into(), "locked".into()])
            .is_err());

        // Oversized multi-chunk AUTHENTICATE must be rejected
        let mut sm4 = SaslStateMachine::new(cfg);
        sm4.start();
        let chunk = "A".repeat(SASL_CHUNK_SIZE);
        let mut rejected = false;
        for _ in 0..200 {
            if sm4.handle_authenticate(&chunk).is_err() {
                rejected = true;
                break;
            }
        }
        assert!(rejected, "expected oversized AUTHENTICATE buffer rejection");
    }
}
