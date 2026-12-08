use super::CredentialError;
use crate::contract::CREDENTIAL_ACK_DEADLINE_MS;
use std::time::{Duration, Instant};

const VERIFY_TIMEOUT: Duration = Duration::from_secs(30);

pub trait Clock {
    fn now(&self) -> Instant;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Intent {
    Start,
    Verify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Purpose {
    AsrConnect = 1,
    TranslationConnect = 2,
    VerifyAsr = 3,
    VerifyTranslation = 4,
    TranslationRequest = 5,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    /// Monotonic ID assigned by the parent at spawn, never taken from a pipe body.
    pub child: u64,
    pub epoch: [u8; 16],
    pub id: [u8; 16],
    pub purpose: Purpose,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct RunId {
    child: u64,
    epoch: [u8; 16],
}

struct Run {
    id: RunId,
    intent: Intent,
    verify_until: Option<Instant>,
    pending: Option<(Request, Instant)>,
    seen: [[u8; 16]; 3],
    used: usize,
    asr_attempts: u8,
    translation_attempts: u8,
    asr_delivered: bool,
    listening: bool,
    last_translation_id: u128,
}

#[derive(Default)]
pub(super) struct Leases {
    active: Option<Run>,
    cancelled: Option<RunId>,
    blocked: bool,
    last_child: u64,
}

impl Leases {
    pub fn begin(
        &mut self,
        intent: Intent,
        epoch: [u8; 16],
        child: u64,
        now: Instant,
    ) -> Result<(), CredentialError> {
        if self.blocked
            || self.active.is_some()
            || self.cancelled.is_some()
            || child <= self.last_child
            || epoch == [0; 16]
        {
            return Err(CredentialError::Denied);
        }
        self.last_child = child;
        self.active = Some(Run {
            id: RunId { child, epoch },
            intent,
            verify_until: (intent == Intent::Verify).then(|| now + VERIFY_TIMEOUT),
            pending: None,
            seen: [[0; 16]; 3],
            used: 0,
            asr_attempts: 0,
            translation_attempts: 0,
            asr_delivered: false,
            listening: false,
            last_translation_id: 0,
        });
        Ok(())
    }

    pub fn mark_listening(
        &mut self,
        child: u64,
        epoch: [u8; 16],
        now: Instant,
    ) -> Result<(), CredentialError> {
        if self.expire_due(now) {
            return Err(CredentialError::TimedOut);
        }
        match self.active.as_mut() {
            Some(run)
                if run.id == (RunId { child, epoch })
                    && run.intent == Intent::Start
                    && run.asr_delivered
                    && run.pending.is_none() =>
            {
                run.listening = true;
                Ok(())
            }
            _ => Err(CredentialError::Denied),
        }
    }

    pub fn reserve(&mut self, request: Request, now: Instant) -> Result<Instant, CredentialError> {
        if self.expire_due(now) {
            return Err(CredentialError::TimedOut);
        }
        let run = self.active.as_mut().ok_or(CredentialError::Denied)?;
        if run.id.child != request.child
            || run.id.epoch != request.epoch
            || request.id == [0; 16]
            || run.seen[..run.used].contains(&request.id)
        {
            return Err(CredentialError::Denied);
        }
        if request.purpose == Purpose::TranslationRequest {
            let id = u128::from_le_bytes(request.id);
            if !run.listening || run.intent != Intent::Start || id <= run.last_translation_id {
                return Err(CredentialError::Denied);
            }
            if run.pending.is_some() {
                return Err(CredentialError::Busy);
            }
            run.last_translation_id = id;
            let deadline = now + Duration::from_millis(CREDENTIAL_ACK_DEADLINE_MS);
            run.pending = Some((request, deadline));
            return Ok(deadline);
        }
        if run.listening {
            return Err(CredentialError::Denied);
        }
        let (attempts, limit) = match (run.intent, request.purpose) {
            (Intent::Start, Purpose::AsrConnect) => (&mut run.asr_attempts, 2),
            (Intent::Verify, Purpose::VerifyAsr) => (&mut run.asr_attempts, 1),
            (Intent::Start, Purpose::TranslationConnect)
            | (Intent::Verify, Purpose::VerifyTranslation) => (&mut run.translation_attempts, 1),
            _ => return Err(CredentialError::Denied),
        };
        if run.pending.is_some() {
            return Err(CredentialError::Busy);
        }
        if *attempts >= limit || run.used == run.seen.len() {
            return Err(CredentialError::Denied);
        }
        *attempts += 1;
        run.seen[run.used] = request.id;
        run.used += 1;
        let mut deadline = now + Duration::from_millis(CREDENTIAL_ACK_DEADLINE_MS);
        if let Some(verify_until) = run.verify_until {
            deadline = deadline.min(verify_until);
        }
        run.pending = Some((request, deadline));
        Ok(deadline)
    }

    pub fn done(&mut self, request: Request, now: Instant) -> Result<(), CredentialError> {
        if self.expire_due(now) {
            return Err(CredentialError::TimedOut);
        }
        let run = self.active.as_mut().ok_or(CredentialError::Denied)?;
        if !matches!(run.pending, Some((pending, _)) if pending == request) {
            return Err(CredentialError::Denied);
        }
        run.pending = None;
        if request.purpose == Purpose::AsrConnect {
            run.asr_delivered = true;
        }
        Ok(())
    }

    pub fn abandon_response(&mut self) {
        if let Some(run) = &mut self.active {
            run.pending = None;
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let run = self.active.as_ref()?;
        run.pending
            .map(|(_, deadline)| deadline)
            .or(run.verify_until)
    }

    pub fn expire_due(&mut self, now: Instant) -> bool {
        if self.next_deadline().is_some_and(|deadline| now >= deadline) {
            self.cancel();
            return true;
        }
        false
    }

    pub fn cancel(&mut self) {
        if let Some(run) = self.active.take() {
            self.cancelled = Some(run.id);
        }
    }

    pub fn block_until_stopped(&mut self) {
        self.blocked = true;
    }

    pub fn stopped(&mut self) {
        self.active = None;
        self.cancelled = None;
        self.blocked = false;
    }

    pub fn child_exited(&mut self, child: u64, epoch: [u8; 16]) -> Result<(), CredentialError> {
        let id = RunId { child, epoch };
        if !self.blocked
            && (self.cancelled == Some(id) || self.active.as_ref().is_some_and(|run| run.id == id))
        {
            self.stopped();
            return Ok(());
        }
        Err(CredentialError::Denied)
    }
}
