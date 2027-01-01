//! Which of a server's addresses can actually be reached.
//!
//! A large host answers from several addresses, and lanes are spread over all
//! of them because each may have an allowance of its own. That assumes every
//! one of them works. From one real line, one of the four GitHub sends files
//! from never answered at all: a quarter of every download went there, was
//! given up on, and was sent there again, and a 13 MB file took anything up to
//! three times as long as it did with a single connection. The same happens to
//! anybody whose IPv6 is advertised and does not work.
//!
//! So a lane's connection is watched while it is being made. That is the
//! precise question: a server slow to *answer* may be looking for the file,
//! but one that has not even been *reached* while its neighbours have is not
//! going to be.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::opening::StartAt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tower_layer::Layer;
use tower_service::Service;

/// How long an address stays at the back of the queue. It is still used when
/// there is no other, so being wrong about one costs nothing much.
const REMEMBERED_FOR: Duration = Duration::from_secs(10 * 60);

/// More than anybody downloads from at once.
const MOST_REMEMBERED: usize = 256;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn unreachable() -> &'static Mutex<HashMap<IpAddr, Instant>> {
    static UNREACHABLE: OnceLock<Mutex<HashMap<IpAddr, Instant>>> = OnceLock::new();
    UNREACHABLE.get_or_init(Mutex::default)
}

/// Remembers that `address` could not be reached just now.
pub fn could_not_reach(address: IpAddr) {
    let mut known = lock(unreachable());
    if known.len() >= MOST_REMEMBERED {
        known.clear();
    }
    known.insert(address, Instant::now());
}

pub fn was_unreachable(address: IpAddr) -> bool {
    lock(unreachable()).get(&address).is_some_and(|at| at.elapsed() < REMEMBERED_FOR)
}

/// The ones that work first, otherwise in the order they came.
pub fn best_first(mut addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addresses.sort_by_key(|address| was_unreachable(address.ip()));
    addresses
}

#[derive(Debug, Default)]
struct Attempt {
    /// When a connection was first wanted.
    asked: Option<Instant>,
    /// When the one being made at the moment was, if there is one.
    waiting: Option<Instant>,
    /// How long the first one took to make.
    took: Option<Duration>,
    refused: bool,
}

/// How a client is getting on with making its first connection.
#[derive(Debug, Clone, Default)]
pub struct Reach(Arc<Mutex<Attempt>>);

impl Reach {
    /// How long the first connection took, once there is one.
    pub fn took(&self) -> Option<Duration> {
        lock(&self.0).took
    }

    /// Whether a connection is being made and has been for this long.
    ///
    /// Of whichever is the latest: a redirect to another host makes a second.
    pub fn is_stuck(&self, patience: Duration) -> bool {
        lock(&self.0).waiting.is_some_and(|since| since.elapsed() >= patience)
    }

    /// Whether it has been trying for longer than `patience`, or been told no,
    /// without ever having got anywhere.
    pub fn is_getting_nowhere(&self, patience: Duration) -> bool {
        let attempt = lock(&self.0);
        attempt.took.is_none()
            && (attempt.refused || attempt.asked.is_some_and(|asked| asked.elapsed() >= patience))
    }
}

impl<S> Layer<S> for Reach {
    type Service = Watched<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Watched { inner, reach: self.clone() }
    }
}

/// A connector that notes how it went.
#[derive(Debug, Clone)]
pub struct Watched<S> {
    inner: S,
    reach: Reach,
}

impl<S, R> Service<R> for Watched<S>
where
    S: Service<R>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: R) -> Self::Future {
        let reach = self.reach.clone();
        let asked = Instant::now();
        {
            let mut attempt = lock(&reach.0);
            attempt.asked.get_or_insert(asked);
            attempt.waiting = Some(asked);
        }
        let connecting = self.inner.call(request);
        Box::pin(async move {
            let outcome = connecting.await;
            let mut attempt = lock(&reach.0);
            attempt.waiting = None;
            match &outcome {
                Ok(_) => {
                    attempt.took.get_or_insert(asked.elapsed());
                }
                Err(_) => attempt.refused = true,
            }
            drop(attempt);
            outcome
        })
    }
}

/// Looks names up as usual, and then puts the addresses in a useful order.
#[derive(Debug, Clone, Default)]
pub struct Lookup {
    from: StartAt,
    /// Answers given without asking anybody.
    instead: Option<Arc<[SocketAddr]>>,
    /// The order they were put in last time.
    order: Arc<Mutex<Vec<IpAddr>>>,
}

impl Lookup {
    pub(crate) fn new(from: StartAt, instead: Option<Arc<[SocketAddr]>>) -> Self {
        Self { from, instead, order: Arc::default() }
    }

    /// The address asked first, unless it was the only one.
    pub fn tried_first(&self) -> Option<IpAddr> {
        let order = lock(&self.order);
        order.first().copied().filter(|_| order.len() > 1)
    }

    /// The ones that come after it.
    pub fn others(&self) -> Vec<IpAddr> {
        lock(&self.order).iter().skip(1).copied().collect()
    }
}

impl Resolve for Lookup {
    fn resolve(&self, name: Name) -> Resolving {
        let this = self.clone();
        Box::pin(async move {
            let found = match &this.instead {
                Some(addresses) => addresses.to_vec(),
                None => tokio::net::lookup_host((name.as_str(), 0)).await?.collect(),
            };
            let mut addresses = best_first(found);
            if !addresses.is_empty() {
                let skip = this.from.skip % addresses.len();
                addresses.rotate_left(skip);
            }
            // Asked for by name rather than by its place, which is not the same
            // from one lookup to the next.
            addresses.sort_by_key(|address| this.from.address != Some(address.ip()));
            *lock(&this.order) = addresses.iter().map(SocketAddr::ip).collect();
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(last: u8) -> SocketAddr {
        SocketAddr::from(([198, 51, 100, last], 443))
    }

    #[test]
    fn an_address_that_failed_goes_to_the_back() {
        could_not_reach(at(2).ip());
        assert_eq!(best_first(vec![at(2), at(1), at(3)]), [at(1), at(3), at(2)]);
    }

    #[tokio::test]
    async fn a_second_attempt_starts_from_another_address() {
        let known: Arc<[SocketAddr]> = Arc::from([at(11), at(12), at(13)]);
        for (skip, expected) in [(0, at(11)), (1, at(12)), (4, at(12))] {
            let from = StartAt { skip, address: None };
            let lookup = Lookup::new(from, Some(Arc::clone(&known)));
            let found: Vec<_> =
                lookup.resolve("files.test".parse().unwrap()).await.unwrap().collect();
            assert_eq!(found.len(), 3, "the others are still there to fall back on");
            assert_eq!(found[0], expected);
            assert_eq!(lookup.tried_first(), Some(expected.ip()));
            assert_eq!(lookup.others().len(), 2);
        }
        let from = StartAt { skip: 0, address: Some(at(13).ip()) };
        let lookup = Lookup::new(from, Some(known));
        let found: Vec<_> = lookup.resolve("files.test".parse().unwrap()).await.unwrap().collect();
        assert_eq!(found, [at(13), at(11), at(12)]);
    }

    #[test]
    fn only_a_connection_that_was_wanted_can_be_getting_nowhere() {
        let reach = Reach::default();
        assert!(!reach.is_getting_nowhere(Duration::ZERO));
        lock(&reach.0).asked = Some(Instant::now());
        assert!(reach.is_getting_nowhere(Duration::ZERO));
        assert!(!reach.is_getting_nowhere(Duration::from_secs(60)));
        lock(&reach.0).refused = true;
        assert!(reach.is_getting_nowhere(Duration::from_secs(60)));
        // One that was made settles it, whatever comes of later ones.
        lock(&reach.0).took = Some(Duration::from_millis(20));
        assert!(!reach.is_getting_nowhere(Duration::ZERO));
    }
}
