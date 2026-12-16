use konnect_ipc::gen::kiapi;
use nng::options::Options;
use prost::Message;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// An already-listening in-process KiCad IPC double.
///
/// The guard owns the endpoint for its entire lifetime. Dropping it closes the
/// shared NNG socket, wakes the receive loop, joins the worker, and releases
/// the endpoint name. Tests therefore never probe and relinquish a TCP port or
/// leave a detached mock thread behind.
pub(crate) struct MockIpcServer {
    address: String,
    control: nng::Socket,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl MockIpcServer {
    pub(crate) fn spawn(
        purpose: &str,
        respond: impl Fn(kiapi::common::ApiRequest) -> kiapi::common::ApiResponse + Send + 'static,
    ) -> Self {
        static NEXT_SERVER: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT_SERVER.fetch_add(1, Ordering::Relaxed);
        Self::spawn_at(
            format!(
                "inproc://konnect-core-{}-{sequence}-{purpose}",
                std::process::id()
            ),
            respond,
        )
    }

    /// As [`Self::spawn`], on an endpoint the caller names.
    ///
    /// Lets one test replace the KiCad behind a *running* server without
    /// rebuilding it — the only way to exercise a session whose editor changes
    /// under it, since the endpoint is fixed when the server is configured.
    /// The previous guard must be dropped first; it releases the name.
    pub(crate) fn spawn_at(
        address: String,
        respond: impl Fn(kiapi::common::ApiRequest) -> kiapi::common::ApiResponse + Send + 'static,
    ) -> Self {
        let socket = nng::Socket::new(nng::Protocol::Rep0).expect("mock rep socket");
        // Pass 33 review L5: an idle gap between two requests (a slow tool
        // under suite load) must not end the mock. The receive timeout only
        // lets the worker look again; it stops when Drop closes the socket.
        socket
            .set_opt::<nng::options::RecvTimeout>(Some(MOCK_IDLE_POLL))
            .expect("mock receive timeout");
        socket.listen(&address).expect("mock listen");

        let control = socket.clone();
        let worker = std::thread::spawn(move || {
            loop {
                let message = match socket.recv() {
                    Ok(message) => message,
                    Err(nng::Error::TimedOut) => continue,
                    Err(_) => break,
                };
                let Ok(request) = kiapi::common::ApiRequest::decode(message.as_slice()) else {
                    break;
                };
                let response = respond(request);
                let output = nng::Message::from(response.encode_to_vec().as_slice());
                if socket.send(output).is_err() {
                    break;
                }
            }
        });

        Self {
            address,
            control,
            worker: Some(worker),
        }
    }

    pub(crate) fn address(&self) -> &str {
        &self.address
    }
}

/// A mock KiCad in front of another (review F-COMMIT1): every request is
/// forwarded to `inner`, except that once a commit went through (an
/// `EndCommit` answered OK, or a `CreateItems` / `DeleteItems` outside a
/// commit, which KiCad commits by itself) each command whose type name ends with one of `fail`
/// is answered with `status` and an error message instead. This is "the step
/// after the commit fails" for any tool, with the tool's own mock behind it.
pub(crate) struct FaultAfterCommit {
    front: MockIpcServer,
    _inner: MockIpcServer,
    committed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FaultAfterCommit {
    pub(crate) fn wrap(inner: MockIpcServer, fail: &'static [&'static str], status: kiapi::common::ApiStatusCode) -> Self {
        Self::wrap_first(inner, fail, status, usize::MAX)
    }

    /// As [`Self::wrap`], failing only the first `times` matching commands
    /// after the commit (a read that fails once, then KiCad answers again).
    pub(crate) fn wrap_first(inner: MockIpcServer, fail: &'static [&'static str], status: kiapi::common::ApiStatusCode, times: usize) -> Self {
        Self::wrap_with(inner, fail, status, times, false)
    }

    /// As [`Self::wrap`], failing the matching commands from the start (not
    /// only after a commit): e.g. an `EndCommit` that KiCad does not answer.
    pub(crate) fn wrap_from_start(inner: MockIpcServer, fail: &'static [&'static str], status: kiapi::common::ApiStatusCode) -> Self {
        Self::wrap_with(inner, fail, status, usize::MAX, true)
    }

    fn wrap_with(inner: MockIpcServer, fail: &'static [&'static str], status: kiapi::common::ApiStatusCode, times: usize, from_start: bool) -> Self {
        let left = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(times));
        let inner_address = inner.address().to_string();
        let committed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(from_start));
        let open = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = committed.clone();
        let front = MockIpcServer::spawn("fault-after-commit", move |request| {
            let name = request.message.as_ref().map(|m| m.type_url.rsplit('.').next().unwrap_or("").to_string()).unwrap_or_default();
            if seen.load(Ordering::SeqCst) && fail.iter().any(|f| name.ends_with(f)) && left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                return kiapi::common::ApiResponse {
                    status: Some(kiapi::common::ApiResponseStatus {
                        status: status as i32,
                        error_message: format!("injected: {name} after the commit"),
                    }),
                    header: None,
                    message: None,
                };
            }
            let socket = nng::Socket::new(nng::Protocol::Req0).expect("proxy socket");
            socket.set_opt::<nng::options::RecvTimeout>(Some(Duration::from_secs(20))).expect("proxy timeout");
            socket.dial(&inner_address).expect("inner mock");
            socket.send(nng::Message::from(request.encode_to_vec().as_slice())).expect("forward");
            let reply = socket.recv().expect("inner reply");
            let response = kiapi::common::ApiResponse::decode(reply.as_slice()).expect("inner response");
            let ok = response.status.as_ref().is_some_and(|s| s.status == kiapi::common::ApiStatusCode::AsOk as i32);
            match name.as_str() {
                "BeginCommit" if ok => open.store(true, Ordering::SeqCst),
                "EndCommit" if ok => {
                    open.store(false, Ordering::SeqCst);
                    seen.store(true, Ordering::SeqCst);
                }
                "CreateItems" | "DeleteItems" if ok && !open.load(Ordering::SeqCst) => seen.store(true, Ordering::SeqCst),
                _ => {}
            }
            response
        });
        Self { front, _inner: inner, committed }
    }

    pub(crate) fn address(&self) -> &str {
        self.front.address()
    }

    /// Whether a commit went through.
    pub(crate) fn committed(&self) -> bool {
        self.committed.load(Ordering::SeqCst)
    }
}

/// How often an idle mock looks again (it never ends on its own).
const MOCK_IDLE_POLL: Duration = Duration::from_secs(1);

impl Drop for MockIpcServer {
    fn drop(&mut self) {
        self.control.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nng::options::Options;

    /// Pass 33 review L5: a mock idle longer than its receive timeout still
    /// answers (it used to end on the first timeout, so the next request of
    /// a slow test timed out: the pin-swap test's flaky failure).
    #[test]
    fn an_idle_mock_still_answers() {
        let server = MockIpcServer::spawn("idle", |_| ok_response());
        let client = nng::Socket::new(nng::Protocol::Req0).unwrap();
        client.dial(server.address()).unwrap();
        let request = kiapi::common::ApiRequest::default().encode_to_vec();
        client.send(nng::Message::from(request.as_slice())).unwrap();
        client.recv().unwrap();
        std::thread::sleep(MOCK_IDLE_POLL * 2 + Duration::from_millis(300));
        client.send(nng::Message::from(request.as_slice())).unwrap();
        client.set_opt::<nng::options::RecvTimeout>(Some(Duration::from_secs(5))).unwrap();
        assert!(client.recv().is_ok(), "the mock answered after an idle gap");
    }
    use std::collections::HashSet;

    fn ok_response() -> kiapi::common::ApiResponse {
        kiapi::common::ApiResponse {
            status: Some(kiapi::common::ApiResponseStatus {
                status: kiapi::common::ApiStatusCode::AsOk as i32,
                error_message: String::new(),
            }),
            header: None,
            message: None,
        }
    }

    fn round_trip(server: &MockIpcServer) {
        let socket = nng::Socket::new(nng::Protocol::Req0).expect("mock client socket");
        socket
            .set_opt::<nng::options::RecvTimeout>(Some(Duration::from_secs(1)))
            .expect("client timeout");
        socket.dial(server.address()).expect("server is ready");
        let request = kiapi::common::ApiRequest {
            header: None,
            message: None,
        };
        socket
            .send(nng::Message::from(request.encode_to_vec().as_slice()))
            .expect("request");
        let response = socket.recv().expect("response");
        let response = kiapi::common::ApiResponse::decode(response.as_slice()).expect("decode");
        assert_eq!(
            response.status.expect("status").status,
            kiapi::common::ApiStatusCode::AsOk as i32
        );
    }

    #[test]
    fn returned_server_is_already_bound_and_responsive() {
        let server = MockIpcServer::spawn("ready", |_| ok_response());
        round_trip(&server);
    }

    #[test]
    fn concurrent_servers_own_distinct_endpoints() {
        let servers: Vec<_> = (0..64)
            .map(|_| MockIpcServer::spawn("parallel", |_| ok_response()))
            .collect();
        let addresses: HashSet<_> = servers.iter().map(MockIpcServer::address).collect();
        assert_eq!(addresses.len(), servers.len());
        for server in &servers {
            round_trip(server);
        }
    }

    #[test]
    fn dropping_the_guard_closes_and_releases_its_endpoint() {
        let server = MockIpcServer::spawn("release", |_| ok_response());
        let address = server.address().to_string();
        drop(server);

        let replacement = nng::Socket::new(nng::Protocol::Rep0).expect("replacement socket");
        replacement
            .listen(&address)
            .expect("the dropped guard releases the in-process endpoint");
    }

    #[test]
    fn responder_failure_still_releases_the_endpoint() {
        let server = MockIpcServer::spawn("failed-response", |_| panic!("mock responder failed"));
        let address = server.address().to_string();
        let socket = nng::Socket::new(nng::Protocol::Req0).expect("mock client socket");
        socket
            .set_opt::<nng::options::RecvTimeout>(Some(Duration::from_secs(1)))
            .expect("client timeout");
        socket.dial(server.address()).expect("server is ready");
        let request = kiapi::common::ApiRequest {
            header: None,
            message: None,
        };
        socket
            .send(nng::Message::from(request.encode_to_vec().as_slice()))
            .expect("request");
        assert!(socket.recv().is_err(), "failed responder must not reply");
        drop(socket);
        drop(server);

        let replacement = nng::Socket::new(nng::Protocol::Rep0).expect("replacement socket");
        replacement
            .listen(&address)
            .expect("a failed worker must not leak its endpoint");
    }

    #[test]
    fn repeated_fixture_lifecycles_remain_ready_and_releasable() {
        for _ in 0..32 {
            let server = MockIpcServer::spawn("repeated", |_| ok_response());
            round_trip(&server);
            let address = server.address().to_string();
            drop(server);

            let replacement = nng::Socket::new(nng::Protocol::Rep0).expect("replacement socket");
            replacement
                .listen(&address)
                .expect("each fixture lifecycle releases its endpoint");
        }
    }
}
