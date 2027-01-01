use std::{
    ffi::c_void,
    ptr,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};
use windows::{
    Win32::Networking::WinHttp::{
        INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
        WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData,
        WinHttpReceiveResponse, WinHttpSendRequest,
    },
    core::{Error, HSTRING, PCWSTR, w},
};

pub const RELEASES_PAGE: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/latest");
const USER_AGENT: &str = concat!("keydock/", env!("CARGO_PKG_VERSION"));
// Delayed so that startup, and the short-lived keydocks in tests/tray_quit.py, make no request.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
// Often only the network was not ready yet, for example right after sign-in.
const RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);
// tag_name sits near the start of the release JSON, so a long asset list can be cut off.
const MAX_BODY_BYTES: usize = 1 << 20;
const READ_CHUNK_BYTES: usize = 8192;

/// The result of one check. `manual` means a click on **Check for updates** waits for it.
pub struct Answer {
    pub manual: bool,
    pub outcome: Outcome,
}

/// Checks for a newer release after FIRST_CHECK_DELAY and then daily, or after RETRY_INTERVAL if a
/// check failed. A send on `requests` checks at once, also during a wait. Each result goes to
/// `results`, and `wake` runs after each send. The thread ends when either channel closes.
pub fn spawn_checker(
    requests: Receiver<()>,
    results: Sender<Answer>,
    wake: impl Fn() + Send + 'static,
) {
    thread::spawn(move || {
        run_checker(requests, results, wake, FIRST_CHECK_DELAY, check_github);
    });
}

/// The checker loop. `check` does one real check; `first_delay` is the wait before the first one.
fn run_checker(
    requests: Receiver<()>,
    results: Sender<Answer>,
    wake: impl Fn(),
    first_delay: Duration,
    mut check: impl FnMut() -> Outcome,
) {
    let mut wait = first_delay;
    loop {
        let Some(asked) = next_check(&requests, wait) else {
            return;
        };
        let outcome = check();
        // A click during the check gets this answer too, so it needs no second request. Drained
        // first: `asked ||` would skip the drain and leave the click for another check.
        let manual = drain_requests(&requests) || asked;
        let pause = match outcome {
            Outcome::Failed(_) => RETRY_INTERVAL,
            Outcome::UpToDate | Outcome::Available(_) => CHECK_INTERVAL,
        };
        if results.send(Answer { manual, outcome }).is_err() {
            return;
        }
        wake();
        wait = pause;
    }
}

fn check_github() -> Outcome {
    match api_path() {
        None => Outcome::Failed("the repository is not on GitHub".into()),
        Some(path) => match fetch(&path) {
            Ok((status, body)) => outcome(status, &body, env!("CARGO_PKG_VERSION")),
            Err(error) => Outcome::Failed(describe(&error)),
        },
    }
}

/// Waits up to `wait` for a request. `Some(true)` for a request, `Some(false)` when the wait ends
/// first, and `None` once the sender is gone. Requests that queue up meanwhile count as one.
fn next_check(requests: &Receiver<()>, wait: Duration) -> Option<bool> {
    match requests.recv_timeout(wait) {
        Ok(()) => {
            drain_requests(requests);
            Some(true)
        }
        Err(RecvTimeoutError::Timeout) => Some(false),
        Err(RecvTimeoutError::Disconnected) => None,
    }
}

/// Takes every queued request; returns whether there were any.
fn drain_requests(requests: &Receiver<()>) -> bool {
    requests.try_iter().count() > 0
}

/// The toast text that answers a manual check. `current` is the running version.
pub fn message(outcome: &Outcome, current: &str) -> String {
    match outcome {
        Outcome::UpToDate => format!("keydock {current} is up to date."),
        Outcome::Available(tag) => format!(
            "Update available: {tag}. You run {current}. Click \"Download update {tag}\" in the \
             tray menu to open the release page."
        ),
        Outcome::Failed(reason) => format!("Update check failed: {reason}"),
    }
}

fn describe(error: &Error) -> String {
    let message = error.message();
    match message.trim() {
        "" => format!("error {}", error.code()),
        text => text.to_string(),
    }
}

fn api_path() -> Option<String> {
    let repository = env!("CARGO_PKG_REPOSITORY").strip_prefix("https://github.com/")?;
    Some(format!(
        "/repos/{}/releases/latest",
        repository.trim_end_matches('/')
    ))
}

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> windows::core::Result<Self> {
        if raw.is_null() {
            Err(Error::from_thread())
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Nothing useful can happen if closing fails; the handle is gone either way.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn fetch(path: &str) -> windows::core::Result<(u32, String)> {
    unsafe {
        let session = Handle::new(WinHttpOpen(
            &HSTRING::from(USER_AGENT),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        let connection = Handle::new(WinHttpConnect(
            session.0,
            w!("api.github.com"),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        ))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let headers: Vec<u16> = "Accept: application/vnd.github+json"
            .encode_utf16()
            .collect();
        WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, ptr::null_mut())?;
        let mut status = 0u32;
        let mut status_size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut status_size,
            ptr::null_mut(),
        )?;
        let mut body = Vec::new();
        let mut chunk = [0u8; READ_CHUNK_BYTES];
        while body.len() < MAX_BODY_BYTES {
            let mut read = 0u32;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            )?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    UpToDate,
    Available(String),
    Failed(String),
}

const HTTP_OK: u32 = 200;
// GitHub answers 404 while the repository has no release yet.
const HTTP_NOT_FOUND: u32 = 404;

/// Judges a response from GitHub's "latest release" endpoint against the running version.
pub fn outcome(status: u32, body: &str, current: &str) -> Outcome {
    match status {
        HTTP_OK => {}
        HTTP_NOT_FOUND => return Outcome::UpToDate,
        _ => return Outcome::Failed(format!("GitHub answered HTTP {status}")),
    }
    let Some(tag) = tag_name(body) else {
        return Outcome::Failed("the release has no tag".into());
    };
    match (version(tag), version(current)) {
        (Some(latest), Some(running)) if latest > running => Outcome::Available(tag.into()),
        (Some(_), Some(_)) => Outcome::UpToDate,
        _ => Outcome::Failed(format!("unrecognized version {tag:?}")),
    }
}

fn tag_name(body: &str) -> Option<&str> {
    let (_, rest) = body.split_once(r#""tag_name""#)?;
    let rest = rest
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    rest.split_once('"').map(|(tag, _)| tag)
}

fn version(tag: &str) -> Option<(u64, u64, u64)> {
    let mut parts = tag
        .strip_prefix('v')
        .unwrap_or(tag)
        .split('.')
        .map(|part| part.parse().ok());
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) => {
            Some((major, minor, patch))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn release(tag: &str) -> String {
        format!(r#"{{"url":"https://api.github.com/x","tag_name":"{tag}","name":"keydock {tag}"}}"#)
    }

    #[test]
    fn winhttp_errors_without_a_system_message_show_their_code() {
        // ERROR_WINHTTP_NAME_NOT_RESOLVED; Windows' message table does not hold WinHTTP texts.
        let error = Error::from_hresult(windows::core::HRESULT(0x8007_2EE7_u32 as i32));
        assert!(
            describe(&error).contains("0x80072EE7"),
            "{:?}",
            describe(&error)
        );
    }

    #[test]
    fn repository_points_at_the_github_api() {
        assert_eq!(
            api_path().as_deref(),
            Some("/repos/fernandwill/keydock/releases/latest")
        );
    }

    #[test]
    fn newer_release_is_available() {
        assert_eq!(
            outcome(200, &release("v0.2.0"), "0.1.0"),
            Outcome::Available("v0.2.0".into())
        );
    }

    #[test]
    fn versions_compare_as_numbers_not_text() {
        let spaced = r#"{ "tag_name": "v0.10.0" }"#;
        assert_eq!(
            outcome(200, spaced, "0.9.0"),
            Outcome::Available("v0.10.0".into())
        );
    }

    #[test]
    fn same_or_older_release_is_up_to_date() {
        assert_eq!(outcome(200, &release("v0.1.0"), "0.1.0"), Outcome::UpToDate);
        assert_eq!(outcome(200, &release("v0.0.9"), "0.1.0"), Outcome::UpToDate);
    }

    #[test]
    fn no_release_yet_is_up_to_date() {
        assert_eq!(
            outcome(404, r#"{"message":"Not Found"}"#, "0.1.0"),
            Outcome::UpToDate
        );
    }

    #[test]
    fn other_statuses_fail_with_the_status() {
        let Outcome::Failed(reason) =
            outcome(403, r#"{"message":"API rate limit exceeded"}"#, "0.1.0")
        else {
            panic!("403 must fail");
        };
        assert!(reason.contains("403"), "{reason}");
    }

    /// Runs the checker loop on a thread, so a test that hangs fails in `collect_answers`.
    fn run_in_background(
        queue: Receiver<()>,
        first_delay: Duration,
        check: impl FnMut() -> Outcome + Send + 'static,
    ) -> Receiver<Answer> {
        let (results, answers) = mpsc::channel();
        thread::spawn(move || run_checker(queue, results, || {}, first_delay, check));
        answers
    }

    /// Reads answers until the checker ends. Fails if it stays silent for five seconds.
    fn collect_answers(answers: Receiver<Answer>) -> Vec<Answer> {
        let mut all = Vec::new();
        loop {
            match answers.recv_timeout(Duration::from_secs(5)) {
                Ok(answer) => all.push(answer),
                Err(RecvTimeoutError::Disconnected) => return all,
                Err(RecvTimeoutError::Timeout) => panic!("the checker sent nothing for 5 seconds"),
            }
        }
    }

    /// Stands in for GitHub. It sends one click while it runs, then drops the sender, so the
    /// checker ends once nothing else is queued.
    fn fake_check(click: Option<Sender<()>>) -> impl FnMut() -> Outcome + Send + 'static {
        let mut click = click;
        move || {
            if let Some(sender) = click.take() {
                sender.send(()).unwrap();
            }
            Outcome::UpToDate
        }
    }

    #[test]
    fn a_click_during_the_wait_starts_the_check_at_once() {
        let (requests, queue) = mpsc::channel();
        let answers = run_in_background(queue, Duration::from_secs(3600), fake_check(None));
        requests.send(()).unwrap();
        drop(requests);
        let answers = collect_answers(answers);
        assert_eq!(answers.len(), 1);
        assert!(answers[0].manual, "a click answers a manual check");
    }

    #[test]
    fn a_click_during_an_automatic_check_is_answered_by_it() {
        let (requests, queue) = mpsc::channel();
        let answers = run_in_background(queue, Duration::ZERO, fake_check(Some(requests)));
        let answers = collect_answers(answers);
        assert_eq!(answers.len(), 1);
        assert!(answers[0].manual, "the click must be answered as manual");
    }

    #[test]
    fn a_click_during_a_manual_check_starts_no_second_check() {
        let (requests, queue) = mpsc::channel();
        requests.send(()).unwrap();
        let answers =
            run_in_background(queue, Duration::from_secs(3600), fake_check(Some(requests)));
        let answers = collect_answers(answers);
        assert_eq!(answers.len(), 1, "one click, one check and one toast");
        assert!(answers[0].manual);
    }

    #[test]
    fn a_wait_without_a_request_ends_as_automatic() {
        let (_requests, queue) = mpsc::channel::<()>();
        assert_eq!(next_check(&queue, Duration::ZERO), Some(false));
    }

    #[test]
    fn repeated_requests_share_one_check() {
        let (requests, queue) = mpsc::channel();
        for _ in 0..3 {
            requests.send(()).unwrap();
        }
        assert_eq!(next_check(&queue, Duration::ZERO), Some(true));
        assert_eq!(queue.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn a_closed_request_channel_ends_the_checker() {
        let (requests, queue) = mpsc::channel::<()>();
        drop(requests);
        // Five seconds is only a bound: a closed channel must end the wait at once.
        assert_eq!(next_check(&queue, Duration::from_secs(5)), None);
    }

    #[test]
    fn up_to_date_names_the_running_version() {
        assert_eq!(
            message(&Outcome::UpToDate, "0.1.4"),
            "keydock 0.1.4 is up to date."
        );
    }

    #[test]
    fn an_available_release_says_how_to_get_it() {
        assert_eq!(
            message(&Outcome::Available("v0.2.0".into()), "0.1.4"),
            "Update available: v0.2.0. You run 0.1.4. Click \"Download update v0.2.0\" in the \
             tray menu to open the release page."
        );
    }

    #[test]
    fn a_failed_check_shows_the_reason() {
        assert_eq!(
            message(&Outcome::Failed("GitHub answered HTTP 403".into()), "0.1.4"),
            "Update check failed: GitHub answered HTTP 403"
        );
    }

    #[test]
    fn unreadable_tags_fail() {
        assert!(matches!(
            outcome(200, r#"{"name":"x"}"#, "0.1.0"),
            Outcome::Failed(_)
        ));
        assert!(matches!(
            outcome(200, &release("v1.2"), "0.1.0"),
            Outcome::Failed(_)
        ));
        assert!(matches!(
            outcome(200, &release("v1.2.3-rc1"), "0.1.0"),
            Outcome::Failed(_)
        ));
    }
}
