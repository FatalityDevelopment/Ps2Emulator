//! DNAS sessions across connections: the retail client sends C1, C2 and
//! C3 on separate HTTPS connections, tied together by the session ID S1
//! gives it.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use super::{
    Error,
    packet::{
        self, CLIENT_CONNECT, CLIENT_FINAL, CLIENT_PROOF, DISC_FINAL_REPLY, DISC_FINAL_REQUEST,
        Packet, SERVER_CONNECT, SERVER_FINAL, SERVER_PROOF,
    },
    proof::{self, C1Report, S1Fields},
};
use crate::crypto::{self, random};

/// Sessions idle this long are forgotten.
const IDLE_EXPIRY: Duration = Duration::from_secs(10 * 60);
/// S3's result flag on the supported path.
const FINAL_FLAG_OK: u8 = 0;

/// Where a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// S1 sent, C2 expected.
    Challenged,
    /// S2 sent, C3 expected.
    Proven,
    /// S3 sent.
    Complete,
}

#[derive(Debug)]
struct Session {
    mode: u8,
    phase: Phase,
    serial: String,
    disc: Vec<u8>,
    s1: Packet,
    s2: Option<Packet>,
    last_seen: Instant,
}

/// The outcome of one request.
#[derive(Debug)]
pub(crate) struct Outcome {
    /// The reply to send.
    pub(crate) reply: Vec<u8>,
    /// The session's ID, hex.
    pub(crate) session: String,
    /// Where the session is now.
    pub(crate) phase: Phase,
    /// The game serial (from C1).
    pub(crate) serial: String,
    /// The disc's ReadKey ID bytes (from C1).
    pub(crate) disc: Vec<u8>,
    /// S3's 32-byte result, once complete.
    pub(crate) result: Option<[u8; 32]>,
    /// A line for the log about what was decided.
    pub(crate) note: String,
}

/// Finds a title's signed ticket.
pub(crate) trait Tickets: Send + Sync {
    /// The 128-byte ticket for `serial` (`SCUS-97275`), whose C1 had the
    /// lookup ID and operation of `c1`.
    fn ticket(&self, serial: &str, c1: &Packet) -> Result<[u8; 128], Error>;
}

/// Every DNAS session in flight.
pub(crate) struct Sessions {
    sessions: Mutex<HashMap<[u8; 8], Session>>,
    tickets: Box<dyn Tickets>,
}

impl Sessions {
    pub(crate) fn new(tickets: Box<dyn Tickets>) -> Self {
        Self { sessions: Mutex::new(HashMap::new()), tickets }
    }

    /// Sessions in flight.
    #[cfg(test)]
    fn active(&self) -> usize {
        self.sessions.lock().expect("session lock").len()
    }

    /// Handles one DNAS message and returns the reply.
    pub(crate) fn handle(&self, request: &[u8]) -> Result<Outcome, Error> {
        let packet = Packet::parse(request)?;
        let operation = packet.operation();
        let mode = packet::mode(operation);
        if matches!(mode, 0x90 | 0x98 | 0xA2) {
            return Err(Error::unsupported(format!(
                "DNAS mode {mode:02X} needs its own extended reply producer"
            )));
        }
        if operation == DISC_FINAL_REQUEST {
            return self.disc_final(&packet);
        }
        match packet::canonical(operation) {
            CLIENT_CONNECT => self.connect(&packet, mode),
            canonical @ (CLIENT_PROOF | CLIENT_FINAL) => self.continue_session(&packet, canonical),
            _ => Err(Error::format(format!("unexpected DNAS operation {operation:08X}"))),
        }
    }

    fn connect(&self, packet: &Packet, mode: u8) -> Result<Outcome, Error> {
        if !packet::is_normal_mode(mode) {
            return Err(Error::unsupported(format!(
                "DNAS mode {mode:02X} needs its own extended S1 producer"
            )));
        }
        let c1 = packet.with_operation(CLIENT_CONNECT)?;
        let report: C1Report = proof::inspect_c1(&c1)?;
        if !report.problems.is_empty() {
            return Err(Error::crypto(report.problems.join(" ")));
        }
        let ticket = self.tickets.ticket(&report.serial, packet)?;
        let mut header = [0u8; 40];
        header[4..36].copy_from_slice(&random::<32>());
        let challenge_a = [0u8; 8];
        let challenge =
            crypto::des_encrypt(&random::<16>(), &proof::challenge_key(&challenge_a)?, None);
        let fields = S1Fields {
            header,
            challenge_a,
            challenge: challenge.try_into().expect("16 bytes"),
            challenge_b: random(),
            ticket,
            tail: random(),
        };
        let s1 = proof::build_s1(&c1, &fields)?;
        let id = s1.session_id();
        let mut sessions = self.sessions.lock().expect("session lock");
        sessions.retain(|_, session| session.last_seen.elapsed() <= IDLE_EXPIRY);
        if sessions.contains_key(&id) {
            return Err(Error::format("issued session ID collision"));
        }
        let reply = if mode == 0x08 {
            s1.raw().to_vec()
        } else {
            s1.with_operation(packet::in_mode(SERVER_CONNECT, mode)?)?.into_raw()
        };
        let digest = crypto::hex(&crypto::sha1(&ticket)[..8]);
        sessions.insert(
            id,
            Session {
                mode,
                phase: Phase::Challenged,
                serial: report.serial.clone(),
                disc: report.disc.clone(),
                s1,
                s2: None,
                last_seen: Instant::now(),
            },
        );
        Ok(Outcome {
            reply,
            session: crypto::hex(&id),
            phase: Phase::Challenged,
            serial: report.serial,
            disc: report.disc,
            result: None,
            note: format!("S1 issued, ticket SHA-1 {digest}…"),
        })
    }

    fn continue_session(&self, packet: &Packet, canonical: u32) -> Result<Outcome, Error> {
        let id = packet.session_id();
        let mut sessions = self.sessions.lock().expect("session lock");
        let session = sessions
            .get_mut(&id)
            .ok_or_else(|| Error::state("no DNAS session has this ID (expired or never issued)"))?;
        if session.last_seen.elapsed() > IDLE_EXPIRY {
            sessions.remove(&id);
            return Err(Error::state("the DNAS session expired"));
        }
        let received = packet::mode(packet.operation());
        if received != session.mode {
            return Err(Error::format(format!(
                "DNAS mode changed within a session: {:02X} then {received:02X}",
                session.mode
            )));
        }
        let request = packet.with_operation(canonical)?;
        let (reply, result) = match (session.phase, canonical) {
            (Phase::Challenged, CLIENT_PROOF) => {
                proof::verify_c2(&session.s1, &request)?;
                let mut body = vec![2, 1];
                body.extend_from_slice(&random::<128>());
                let s2 = Packet::make(request.header(), SERVER_PROOF, &body)?;
                session.s2 = Some(s2.clone());
                session.phase = Phase::Proven;
                (s2, None)
            }
            (Phase::Proven, CLIENT_FINAL) => {
                let s2 = session.s2.as_ref().expect("S2 sent in this phase");
                packet::same_session(s2, &request)?;
                let result: [u8; 32] = random();
                let mut body = vec![FINAL_FLAG_OK, 0, 0, 0, 32];
                body.extend_from_slice(&result);
                let s3 = Packet::make(request.header(), SERVER_FINAL, &body)?;
                session.phase = Phase::Complete;
                (s3, Some(result))
            }
            (phase, _) => {
                return Err(Error::state(format!(
                    "DNAS operation {:08X} does not fit a session in phase {phase:?}",
                    packet.operation()
                )));
            }
        };
        session.last_seen = Instant::now();
        let phase = session.phase;
        let (serial, disc, mode) = (session.serial.clone(), session.disc.clone(), session.mode);
        if phase == Phase::Complete {
            sessions.remove(&id);
        }
        let reply = if mode == 0x08 {
            reply.into_raw()
        } else {
            reply.with_operation(packet::in_mode(reply.operation(), mode)?)?.into_raw()
        };
        let note = match phase {
            Phase::Proven => "C2 answers the challenge; S2 sent".to_owned(),
            _ => "C3 accepted; S3 sent, login complete".to_owned(),
        };
        Ok(Outcome { reply, session: crypto::hex(&id), phase, serial, disc, result, note })
    }

    /// The `0122` family's own last exchange (`8003` → `8007`).
    fn disc_final(&self, packet: &Packet) -> Result<Outcome, Error> {
        let id = packet.session_id();
        let mut sessions = self.sessions.lock().expect("session lock");
        let session =
            sessions.get(&id).ok_or_else(|| Error::state("no 0122 DNAS session for 8003"))?;
        if session.mode != 0x22 || session.phase != Phase::Proven {
            return Err(Error::state("01228003 needs a verified 0122 C1/C2 exchange"));
        }
        let (serial, disc) = (session.serial.clone(), session.disc.clone());
        sessions.remove(&id);
        let reply = Packet::make(packet.header(), DISC_FINAL_REPLY, &[1])?.into_raw();
        Ok(Outcome {
            reply,
            session: crypto::hex(&id),
            phase: Phase::Complete,
            serial,
            disc,
            result: None,
            note: "0122 final exchange answered".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnas::proof::tests::c1_for;

    struct OneTicket;

    impl Tickets for OneTicket {
        fn ticket(&self, serial: &str, _: &Packet) -> Result<[u8; 128], Error> {
            if serial == "SCUS-97275" { Ok([0x77; 128]) } else { Err(Error::missing("no ticket")) }
        }
    }

    /// The client's side of C2: decrypt the challenge, as the retail game.
    fn c2_for(s1: &[u8]) -> Vec<u8> {
        let s1 = Packet::parse(s1).unwrap();
        let opened = proof::open_s1(&s1).unwrap();
        assert_eq!(&opened[32..160], &[0x77; 128], "the ticket travels in S1");
        let mut body = proof::expected_answer(&opened).unwrap().to_vec();
        body.resize(144, 0);
        Packet::make(s1.header(), CLIENT_PROOF, &body).unwrap().into_raw()
    }

    #[test]
    fn a_full_exchange_completes() {
        let sessions = Sessions::new(Box::new(OneTicket));
        let s1 = sessions.handle(c1_for(b"SCUS97275", [5; 8]).raw()).unwrap();
        assert_eq!(s1.phase, Phase::Challenged);
        assert_eq!(s1.serial, "SCUS-97275");
        assert_eq!(sessions.active(), 1);

        let s2 = sessions.handle(&c2_for(&s1.reply)).unwrap();
        assert_eq!(s2.phase, Phase::Proven);
        let s2 = Packet::parse(&s2.reply).unwrap();
        assert_eq!(s2.operation(), SERVER_PROOF);

        let c3 = Packet::make(s2.header(), CLIENT_FINAL, &[0, 0, 0, 1]).unwrap();
        let s3 = sessions.handle(c3.raw()).unwrap();
        assert_eq!(s3.phase, Phase::Complete);
        assert!(s3.result.is_some());
        assert_eq!(Packet::parse(&s3.reply).unwrap().operation(), SERVER_FINAL);
        assert_eq!(sessions.active(), 0, "a completed session is forgotten");
    }

    #[test]
    fn a_wrong_answer_is_refused() {
        let sessions = Sessions::new(Box::new(OneTicket));
        let s1 = sessions.handle(c1_for(b"SCUS97275", [5; 8]).raw()).unwrap();
        let mut c2 = c2_for(&s1.reply);
        c2[40] ^= 1;
        assert!(sessions.handle(&c2).is_err());
    }

    #[test]
    fn mode_18_uses_its_own_operations() {
        let sessions = Sessions::new(Box::new(OneTicket));
        let c1 = c1_for(b"SCUS97275", [5; 8]).with_operation(0x0118_0000).unwrap();
        let s1 = sessions.handle(c1.raw()).unwrap();
        assert_eq!(Packet::parse(&s1.reply).unwrap().operation(), 0x0118_0005);
        let canonical = Packet::parse(&s1.reply).unwrap().with_operation(SERVER_CONNECT).unwrap();
        let c2 = Packet::parse(&c2_for(canonical.raw())).unwrap().with_operation(0x0118_8001);
        let s2 = sessions.handle(c2.unwrap().raw()).unwrap();
        assert_eq!(Packet::parse(&s2.reply).unwrap().operation(), 0x0118_8006);
    }

    #[test]
    fn a_title_without_a_ticket_fails() {
        let sessions = Sessions::new(Box::new(OneTicket));
        assert!(sessions.handle(c1_for(b"SLUS20000", [5; 8]).raw()).is_err());
    }
}
