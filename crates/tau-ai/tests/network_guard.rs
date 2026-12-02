//! Proof that a CI run is as isolated as it claims to be, asked of the HTTP client the suite
//! actually uses.
//!
//! This test asserts that an external request *fails*. That is false on an ordinary machine with the
//! network up, so it is `#[ignore]`d and CI runs it on purpose, in the same step that then runs the
//! suite under the same environment:
//!
//! ```text
//! cargo test -p tau-ai --test network_guard -- --ignored --nocapture
//! ```
//!
//! It is here because a guard that does not bite turns a green run into a claim about isolation that
//! nobody checked. The first version of the CI step asked `curl` instead, and on Windows the runner
//! answered `curl` through its own system proxy while the environment said otherwise: the job said
//! the network was out of reach, and it was not.
//!
//! The probe asks `tau_ai::http::client`, the builder every provider request in this repository
//! goes through, rather than one assembled here: what matters is whether *that* client can leave,
//! with all the proxy handling it carries — including the `system-proxy` feature, which is where the
//! first version of this guard came apart. It is a diversion, not a firewall. A test that opened a raw socket
//! to an address would sail past it, and this guard would not notice — which is worth knowing before
//! believing that the green of this step says nothing at all about packets, as distinct from saying a
//! great deal about every HTTP request this suite makes.

use std::time::Duration;

/// A host that exists, is external, and answers fast enough that a hang is never mistaken for a
/// block. Nothing here depends on what it says: the test is about not reaching it.
const PROBE: &str = "https://example.com/";

#[tokio::test]
#[ignore = "asserts that an external request fails, which is only true behind a network guard"]
async fn an_external_request_cannot_be_made() {
    // The proxy variables are printed first, because the interesting failure is not "the request
    // worked" on its own but "the request worked with these settings", and CI is not a place to
    // guess about either.
    println!("HTTPS_PROXY = {:?}", std::env::var("HTTPS_PROXY").ok());
    println!("ALL_PROXY   = {:?}", std::env::var("ALL_PROXY").ok());

    let client = tau_ai::http::client(Duration::from_secs(20)).expect("the same client the providers use");
    match client.get(PROBE).send().await {
        Ok(response) => panic!(
            "{PROBE} was reached (status {}), so requests can leave this machine and the suite that follows proves nothing about running without them",
            response.status()
        ),
        Err(error) => println!("refused as it must be: {error}"),
    }
}
