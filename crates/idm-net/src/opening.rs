//! Sending the first request of a download.
//!
//! There is nothing yet to compare with: no other connection has got through,
//! and a server that is slow to be reached looks the same as one that cannot
//! be. A host of several addresses with one dead cost every download that
//! happened to start there seconds of nothing.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client, RequestBuilder, Response};

use crate::auth::AuthState;
use crate::client::ClientError;
use crate::edges::{self, Lookup, Reach};

/// How long the first connection may take before another address is tried
/// beside it, come what may.
const SLOW_TO_CONNECT: Duration = Duration::from_secs(1);

/// How long before somebody goes to see whether another address answers.
///
/// Going to see asks the server for nothing, so being wrong about it costs
/// nothing either. The request itself is another matter: an address good for
/// one visit can be used up by it.
const WORTH_A_LOOK: Duration = Duration::from_millis(250);

/// With another address known to answer, how long the first is given: this
/// many times what the other took. Making a secure connection takes three trips
/// where merely being let in takes one.
const TRIPS: u32 = 4;
const SOONEST: Duration = Duration::from_millis(500);

/// What a client is made with, to start from a particular address.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StartAt {
    /// This many places further down the list than otherwise.
    pub skip: usize,
    /// This one, if the host has it.
    pub address: Option<IpAddr>,
}

/// A client that is watched while it connects.
pub(crate) type Watched = (Client, Reach, Lookup);

#[derive(Debug)]
pub(crate) enum OpeningError {
    Client(ClientError),
    Request(reqwest::Error),
}

/// The answer to a first request.
pub(crate) struct Opened {
    pub response: Response,
    /// Why signing in was not attempted, where it was wanted.
    pub refusal: Option<String>,
    /// The client that got it, whose connection is there to be used again.
    pub client: Client,
    /// How long it took, from when the attempt that succeeded was begun.
    ///
    /// Not from when the first was. What is waited for an address that does not
    /// answer says nothing about the one that did, and everything that is later
    /// judged by how far away the server is would be made that much more
    /// patient.
    pub took: Duration,
}

/// Sends a request, and does not wait long on an address that cannot be
/// reached.
///
/// The first attempt is left running and whichever answers is used.
pub(crate) async fn send(
    client: impl Fn(StartAt) -> Result<Watched, ClientError>,
    request: impl Fn(&Client) -> RequestBuilder,
    auth: Option<&Arc<AuthState>>,
    url: &str,
) -> Result<Opened, OpeningError> {
    let attempt = async |client: Client| {
        let began = Instant::now();
        let (response, refusal) =
            crate::auth::send(request(&client), auth, url).await.map_err(OpeningError::Request)?;
        Ok(Opened { response, refusal, client, took: began.elapsed() })
    };

    let (one, reach, lookup) = client(StartAt::default()).map_err(OpeningError::Client)?;
    let mut first = std::pin::pin!(attempt(one));
    let instead = tokio::select! {
        answer = &mut first => return answer,
        instead = somewhere_else(&reach, &lookup, url) => instead,
    };

    let (other, _, _) = client(instead).map_err(OpeningError::Client)?;
    let mut second = std::pin::pin!(attempt(other));
    tokio::select! {
        answer = &mut first => match answer {
            Ok(answer) => Ok(answer),
            Err(_) => second.await,
        },
        answer = &mut second => match answer {
            Ok(answer) if answer.response.status().is_success() => {
                if reach.is_stuck(SOONEST) && let Some(dead) = lookup.tried_first() {
                    edges::could_not_reach(dead);
                }
                Ok(answer)
            }
            // An address good for one visit may have been used up by the first
            // attempt, so a refusal of the second is not yet the answer.
            other => match first.await {
                Ok(answer) => Ok(answer),
                Err(_) => other,
            },
        },
    }
}

/// Waits until it is time to try another address, and says which.
///
/// For ever, if the connection is made or there is no other.
async fn somewhere_else(reach: &Reach, lookup: &Lookup, url: &str) -> StartAt {
    let port = crate::Url::parse(url).ok().and_then(|url| url.port_or_known_default());
    let mut looking = None;
    let mut looked = false;
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if lookup.tried_first().is_none() {
            continue;
        }
        if !reach.is_stuck(WORTH_A_LOOK) {
            // Connected, and if it is sent on to another host, that is a
            // connection to be made afresh.
            (looking, looked) = (None, false);
            continue;
        }
        if !looked {
            looked = true;
            let others = lookup.others();
            looking = Some(tokio::spawn(async move {
                match port {
                    Some(port) => whoever_answers(others, port).await,
                    None => None,
                }
            }));
        }
        if let Some(found) = looking.take_if(|looking| looking.is_finished())
            && let Ok(Some((address, took))) = found.await
        {
            let enough = (took * TRIPS).clamp(SOONEST, SLOW_TO_CONNECT);
            while reach.is_stuck(WORTH_A_LOOK) {
                if reach.is_stuck(enough) {
                    return StartAt { skip: 0, address: Some(address) };
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        if reach.is_stuck(SLOW_TO_CONNECT) {
            return StartAt { skip: 1, address: None };
        }
    }
}

/// The first of these to let somebody in, and how long it took about it.
///
/// Through a proxy they are the proxy's own, where the port is a guess. Nobody
/// answers then, and the longer wait applies.
async fn whoever_answers(others: Vec<IpAddr>, port: u16) -> Option<(IpAddr, Duration)> {
    let mut knocking = tokio::task::JoinSet::new();
    for address in others {
        knocking.spawn(async move {
            let began = Instant::now();
            let door = tokio::net::TcpStream::connect(SocketAddr::new(address, port));
            match tokio::time::timeout(SLOW_TO_CONNECT, door).await {
                Ok(Ok(_)) => Some((address, began.elapsed())),
                _ => None,
            }
        });
    }
    while let Some(answer) = knocking.join_next().await {
        if let Ok(Some(found)) = answer {
            return Some(found);
        }
    }
    None
}
