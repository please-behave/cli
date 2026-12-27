//! Sends the requests of one command and repeats them during a short outage (why:DEC-0078).
use super::{DELIVERY_TIMEOUT, single_header, unreachable};
use crate::config::PublishSettings;
use anyhow::Result;
use std::{
    cell::Cell,
    io::{self, Write as _},
    thread,
    time::{Duration, Instant},
};
use ureq::{
    Body,
    http::{HeaderValue, Response, Uri},
};

const FIRST_PAUSE: Duration = Duration::from_millis(500);
const LONGEST_PAUSE: Duration = Duration::from_secs(5);

/// The first failure of a command starts the time that all its deliveries share.
#[derive(Default)]
pub struct Outage(Cell<Option<Instant>>);

impl Outage {
    fn pause(&self, limit: Duration, repetition: u32) -> Option<Duration> {
        if limit.is_zero() {
            return None;
        }
        let began = self.0.get().unwrap_or_else(|| {
            let _ = writeln!(
                io::stderr().lock(),
                "The gateway did not take the delivery. Trying again for up to {} s.",
                limit.as_secs()
            );
            Instant::now()
        });
        self.0.set(Some(began));
        let left = limit
            .checked_sub(began.elapsed())
            .filter(|left| !left.is_zero())?;
        let pause = FIRST_PAUSE.saturating_mul(2_u32.saturating_pow(repetition));
        Some(pause.min(LONGEST_PAUSE).min(left))
    }
}

/// When a delivery may be sent again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repeat {
    /// The receiver counts a repeated delivery as another one.
    WhenNotTaken,
    /// A repeated delivery has no further effect.
    WhenUnanswered,
}

pub(crate) struct Sender<'a> {
    authorization: HeaderValue,
    limit: Duration,
    repeat: Repeat,
    outage: &'a Outage,
}

impl<'a> Sender<'a> {
    pub(crate) fn new(
        authorization: HeaderValue,
        settings: &PublishSettings,
        repeat: Repeat,
        outage: &'a Outage,
    ) -> Self {
        Self {
            authorization,
            limit: Duration::from_secs(settings.retry_seconds),
            repeat,
            outage,
        }
    }

    pub(crate) fn post(
        &self,
        endpoint: &Uri,
        body: &[u8],
        destination: &str,
    ) -> Result<Response<Body>> {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(DELIVERY_TIMEOUT))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .new_agent();
        let mut repetition = 0;
        loop {
            let result = agent
                .post(endpoint)
                .header("Authorization", &self.authorization)
                .header("Content-Type", "application/json")
                .send(body);
            if self.may_repeat(&result)
                && let Some(pause) = self.outage.pause(self.limit, repetition)
            {
                thread::sleep(pause);
                repetition += 1;
                continue;
            }
            return result.map_err(|error| {
                unreachable(&format!(
                    "could not reach the {destination} gateway or receive its response: {}",
                    Failure::of(&error).cause()
                ))
            });
        }
    }

    fn may_repeat(&self, result: &Result<Response<Body>, ureq::Error>) -> bool {
        let repeats_unanswered = self.repeat == Repeat::WhenUnanswered;
        match result {
            Ok(response) => {
                // A proxy answers in place of a gateway that is being replaced.
                let from_proxy = single_header(response.headers(), "x-request-id").is_none();
                match response.status().as_u16() {
                    503 => true,
                    404 | 502 => from_proxy,
                    504 => repeats_unanswered,
                    _ => false,
                }
            }
            Err(error) => match Failure::of(error) {
                Failure::HostNotFound | Failure::NotConnected | Failure::Refused => true,
                Failure::TimedOut | Failure::Broken => repeats_unanswered,
                Failure::CertificateRejected | Failure::Tls | Failure::Other => false,
            },
        }
    }
}

enum Failure {
    HostNotFound,
    NotConnected,
    Refused,
    TimedOut,
    Broken,
    CertificateRejected,
    Tls,
    Other,
}

impl Failure {
    fn of(error: &ureq::Error) -> Self {
        match error {
            ureq::Error::Timeout(_) => Self::TimedOut,
            ureq::Error::HostNotFound => Self::HostNotFound,
            ureq::Error::ConnectionFailed => Self::NotConnected,
            ureq::Error::Tls(_) | ureq::Error::Rustls(_) => Self::Tls,
            ureq::Error::Io(error) => Self::of_io(error),
            _ => Self::Other,
        }
    }

    fn of_io(error: &io::Error) -> Self {
        // rustls errors arrive wrapped in I/O errors, and ureq does not re-export their type.
        if error.to_string().starts_with("invalid peer certificate") {
            return Self::CertificateRejected;
        }
        match error.kind() {
            io::ErrorKind::ConnectionRefused => Self::Refused,
            io::ErrorKind::InvalidData => Self::Tls,
            io::ErrorKind::TimedOut => Self::TimedOut,
            io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::AddrNotAvailable => Self::NotConnected,
            _ => Self::Broken,
        }
    }

    /// A fixed phrase, because the library's error text can echo the URL or a proxy.
    fn cause(&self) -> &'static str {
        match self {
            Self::HostNotFound => "the host name did not resolve",
            Self::NotConnected => "the connection failed",
            Self::Refused => "the connection was refused",
            Self::TimedOut => "the request timed out",
            Self::Broken => "the connection broke",
            Self::CertificateRejected => "the TLS certificate was rejected",
            Self::Tls => "the TLS handshake failed",
            Self::Other => "the exchange failed",
        }
    }
}
