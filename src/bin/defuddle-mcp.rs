use std::error::Error;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use defuddle_rs::FetchLimits;
use defuddle_rs::mcp::{ClientListener, DefuddleMcpServer, OutcomeLimits};
use rmcp::{
    ServiceExt,
    transport::{stdio, streamable_http_server::StreamableHttpServerConfig},
};
use tokio::io::{AsyncRead, ReadBuf};

const DEFAULT_BIND: &str = "127.0.0.1:8080";
const DEFAULT_PATH: &str = "/mcp";
const LIMITS_FILE: &str = "defuddle-limits.toml";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("stdio") => {
            args.next();
            run_stdio(args).await?;
        }
        Some("http") => {
            args.next();
            run_http(args).await?;
        }
        Some("--help") | Some("-h") | Some("help") => print_help(),
        // stdio is the mode when none is named, so its options may come first.
        None => run_stdio(args).await?,
        Some(option) if option.starts_with('-') => run_stdio(args).await?,
        Some(other) => {
            eprintln!("unknown mode: {other}\n");
            print_help();
            std::process::exit(2);
        }
    }
    Ok(())
}

async fn run_stdio(args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let options = CommonOptions::parse(args)?;
    let Limits {
        fetch: limits,
        max_message_bytes,
        ..
    } = options.limits.chosen()?;
    let server = match options.workspace_root {
        Some(root) => DefuddleMcpServer::with_workspace_root(Some(root), limits),
        None => DefuddleMcpServer::new(limits),
    };
    let (stdin, stdout) = stdio();
    let exceeded = Arc::new(AtomicBool::new(false));
    let stdin = BoundedLines {
        inner: stdin,
        maximum: max_message_bytes.get(),
        line: 0,
        exceeded: Arc::clone(&exceeded),
    };
    // The refused read ends the session, which the service reports as a close.
    let outcome = match server.serve((stdin, stdout)).await {
        Ok(running) => running
            .waiting()
            .await
            .map(drop)
            .map_err(Box::<dyn Error>::from),
        Err(error) => Err(error.into()),
    };
    if exceeded.load(Ordering::Relaxed) {
        return Err(
            format!("a client message exceeds --max-message-bytes ({max_message_bytes})").into(),
        );
    }
    outcome
}

/// Standard input that fails once one line, its newline included, is longer
/// than `maximum`; the MCP transport itself reads a line of any length.
struct BoundedLines {
    inner: tokio::io::Stdin,
    maximum: usize,
    line: usize,
    exceeded: Arc<AtomicBool>,
}

impl AsyncRead for BoundedLines {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        ready!(Pin::new(&mut self.inner).poll_read(context, buffer))?;
        for byte in &buffer.filled()[before..] {
            self.line += 1;
            if self.line > self.maximum {
                self.exceeded.store(true, Ordering::Relaxed);
                return Poll::Ready(Err(std::io::Error::other(
                    "a message exceeds --max-message-bytes",
                )));
            }
            if *byte == b'\n' {
                self.line = 0;
            }
        }
        Poll::Ready(Ok(()))
    }
}

async fn run_http(args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let options = HttpOptions::parse(args)?;
    let path = normalize_path(&options.path);
    let Limits {
        fetch: limits,
        max_message_bytes,
        mut report,
    } = options.limits.chosen()?;

    let config = StreamableHttpServerConfig::default()
        .with_json_response(options.json_response)
        .with_max_request_body_bytes(max_message_bytes.get());
    // A limit is given exactly when there are sessions to limit.
    let service = match options.max_sessions {
        Some(max_sessions) => {
            // Only a server that keeps sessions keeps outcomes by them.
            let (outcomes, said) = options.limits.outcomes()?;
            report += &said;
            DefuddleMcpServer::streamable_http_router(
                &path,
                config,
                options.workspace_root,
                max_sessions,
                limits,
                outcomes,
            )
        }
        None => {
            DefuddleMcpServer::stateless_http_router(&path, config, options.workspace_root, limits)
        }
    };
    if options.listen_stdin {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            use std::os::unix::net::UnixListener;

            let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
            validate_inherited_listener(&fd)?;
            let listener = UnixListener::from(fd);
            listener.local_addr()?;
            listener.set_nonblocking(true)?;
            let listener = ClientListener::new(tokio::net::UnixListener::from_std(listener)?);
            axum::serve(listener, service).await?;
            return Ok(());
        }
        #[cfg(not(unix))]
        return Err("Unix socket activation is unsupported on this platform".into());
    }

    let bind = options.bind.as_deref().unwrap_or(DEFAULT_BIND);
    let listener = tokio::net::TcpListener::bind(bind).await?;

    eprintln!(
        "defuddle-mcp serving streamable HTTP on http://{}{path}{report}",
        listener.local_addr()?
    );

    axum::serve(ClientListener::new(listener), service).await?;
    Ok(())
}

/// Refuse an inherited stdin that is not a listening stream socket. Without this, a
/// connected, datagram or never-listened socket makes `accept` fail forever while the
/// server looks healthy.
#[cfg(unix)]
fn validate_inherited_listener(fd: &std::os::fd::OwnedFd) -> Result<(), Box<dyn Error>> {
    use std::os::fd::AsRawFd;

    let socket_option = |name: libc::c_int| -> std::io::Result<libc::c_int> {
        let mut value: libc::c_int = 0;
        let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `fd` is an open descriptor owned for the duration of the call, and
        // `value`/`length` describe a writable buffer of exactly one c_int.
        let result = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                name,
                (&raw mut value).cast(),
                &mut length,
            )
        };
        if result == 0 {
            Ok(value)
        } else {
            Err(std::io::Error::last_os_error())
        }
    };

    let socket_type = socket_option(libc::SO_TYPE)
        .map_err(|error| format!("--listen-stdin: stdin is not a socket: {error}"))?;
    if socket_type != libc::SOCK_STREAM {
        return Err(format!(
            "--listen-stdin: stdin is not a stream socket (SO_TYPE={socket_type}); expected a listening Unix stream socket"
        )
        .into());
    }
    let accepting = socket_option(libc::SO_ACCEPTCONN)
        .map_err(|error| format!("--listen-stdin: cannot read SO_ACCEPTCONN on stdin: {error}"))?;
    if accepting == 0 {
        return Err("--listen-stdin: stdin socket is not listening (SO_ACCEPTCONN=0); expected a listening Unix stream socket".into());
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct HttpOptions {
    bind: Option<String>,
    listen_stdin: bool,
    path: String,
    workspace_root: Option<PathBuf>,
    stateless: bool,
    json_response: bool,
    max_sessions: Option<NonZeroUsize>,
    limits: LimitFlags,
}

/// The limits the command line has given; the limits file has the others.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitFlags {
    max_body_bytes: Option<NonZeroUsize>,
    max_redirects: Option<NonZeroUsize>,
    max_message_bytes: Option<NonZeroUsize>,
    kept_outcomes: Option<NonZeroUsize>,
    kept_outcome_bytes: Option<NonZeroUsize>,
}

impl LimitFlags {
    /// Reads the value of `flag` when it names a limit.
    fn read(
        &mut self,
        flag: &str,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<bool, Box<dyn Error>> {
        let slot = match flag {
            "--max-body-bytes" => &mut self.max_body_bytes,
            "--max-redirects" => &mut self.max_redirects,
            "--max-message-bytes" => &mut self.max_message_bytes,
            "--kept-outcomes" => &mut self.kept_outcomes,
            "--kept-outcome-bytes" => &mut self.kept_outcome_bytes,
            _ => return Ok(false),
        };
        *slot = Some(
            expect_value(args, flag)?
                .parse()
                .map_err(|error| format!("{flag}: {error}"))?,
        );
        Ok(true)
    }

    /// How many outcomes a sessionful server keeps and how large each may be,
    /// and what the listening line says about that.
    fn outcomes(&self) -> Result<(OutcomeLimits, String), Box<dyn Error>> {
        let mut opened: Option<LimitsFile> = None;
        let mut pick = |name: &str,
                        operator: Option<NonZeroUsize>,
                        from_file: fn(&LimitsFile) -> NonZeroUsize|
         -> Result<(NonZeroUsize, String), Box<dyn Error>> {
            let (value, source) = match (operator, &opened) {
                (Some(value), _) => (value, "operator"),
                (None, Some(file)) => (from_file(file), "file"),
                (None, None) => (from_file(opened.insert(LimitsFile::load()?)), "file"),
            };
            Ok((value, format!(" {name}={value}({source})")))
        };
        let (kept_outcomes, kept) = pick("kept_outcomes", self.kept_outcomes, |file| {
            file.kept_outcomes
        })?;
        let (kept_outcome_bytes, bytes) =
            pick("kept_outcome_bytes", self.kept_outcome_bytes, |file| {
                file.kept_outcome_bytes
            })?;
        let limits = OutcomeLimits {
            kept_outcomes,
            kept_outcome_bytes,
        };
        Ok((limits, kept + &bytes))
    }

    /// The operator's value of each limit, or else the file's. The file is
    /// opened when a value is first needed from it.
    fn chosen(&self) -> Result<Limits, Box<dyn Error>> {
        let mut opened: Option<LimitsFile> = None;
        let mut pick = |name: &str,
                        operator: Option<NonZeroUsize>,
                        from_file: fn(&LimitsFile) -> NonZeroUsize|
         -> Result<(NonZeroUsize, String), Box<dyn Error>> {
            let (value, source) = match (operator, &opened) {
                (Some(value), _) => (value, "operator"),
                (None, Some(file)) => (from_file(file), "file"),
                (None, None) => (from_file(opened.insert(LimitsFile::load()?)), "file"),
            };
            Ok((value, format!(" {name}={value}({source})")))
        };
        let (max_body_bytes, body) = pick("max_body_bytes", self.max_body_bytes, |file| {
            file.max_body_bytes
        })?;
        let (max_redirects, redirects) = pick("max_redirects", self.max_redirects, |file| {
            file.max_redirects
        })?;
        let (max_message_bytes, message) =
            pick("max_message_bytes", self.max_message_bytes, |file| {
                file.max_message_bytes
            })?;
        Ok(Limits {
            fetch: FetchLimits {
                max_body_bytes,
                max_redirects,
            },
            max_message_bytes,
            report: body + &redirects + &message,
        })
    }
}

/// The limits one run uses, and what the listening line says about them.
struct Limits {
    fetch: FetchLimits,
    max_message_bytes: NonZeroUsize,
    report: String,
}

/// The limits file shipped in the folder of the program. No number in it is
/// compiled in.
#[derive(Debug, Clone, Copy)]
struct LimitsFile {
    max_body_bytes: NonZeroUsize,
    max_redirects: NonZeroUsize,
    max_message_bytes: NonZeroUsize,
    kept_outcomes: NonZeroUsize,
    kept_outcome_bytes: NonZeroUsize,
}

impl LimitsFile {
    /// Reads the file beside the running program, links resolved. It must
    /// have every limit; the refusal of one that is missing names that one.
    fn load() -> Result<Self, Box<dyn Error>> {
        let path = std::env::current_exe()?
            .canonicalize()?
            .with_file_name(LIMITS_FILE);
        let refused = |reason: String| format!("limits file {}: {reason}", path.display());
        let text = std::fs::read_to_string(&path).map_err(|error| refused(error.to_string()))?;
        let file: LimitFlags = toml::from_str(&text).map_err(|error| refused(error.to_string()))?;
        let need = |name: &str, value: Option<NonZeroUsize>| {
            value.ok_or_else(|| refused(format!("missing field `{name}`")))
        };
        Ok(Self {
            max_body_bytes: need("max_body_bytes", file.max_body_bytes)?,
            max_redirects: need("max_redirects", file.max_redirects)?,
            max_message_bytes: need("max_message_bytes", file.max_message_bytes)?,
            kept_outcomes: need("kept_outcomes", file.kept_outcomes)?,
            kept_outcome_bytes: need("kept_outcome_bytes", file.kept_outcome_bytes)?,
        })
    }
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            bind: None,
            listen_stdin: false,
            path: DEFAULT_PATH.to_string(),
            workspace_root: None,
            stateless: false,
            json_response: false,
            max_sessions: None,
            limits: LimitFlags::default(),
        }
    }
}

impl HttpOptions {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, Box<dyn Error>> {
        let mut options = Self::default();

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bind" => options.bind = Some(expect_value(&mut args, "--bind")?),
                "--listen-stdin" => options.listen_stdin = true,
                "--path" => options.path = expect_value(&mut args, "--path")?,
                "--workspace-root" => {
                    options.workspace_root =
                        Some(PathBuf::from(expect_value(&mut args, "--workspace-root")?))
                }
                "--max-sessions" => {
                    options.max_sessions = Some(
                        expect_value(&mut args, "--max-sessions")?
                            .parse()
                            .map_err(|error| format!("--max-sessions: {error}"))?,
                    )
                }
                "--stateless" => options.stateless = true,
                "--json-response" => options.json_response = true,
                "--help" | "-h" => {
                    print_help();
                    std::process::exit(0);
                }
                other => {
                    if !options.limits.read(other, &mut args)? {
                        return Err(format!("unknown http option: {other}").into());
                    }
                }
            }
        }

        if options.listen_stdin && options.bind.is_some() {
            return Err("--listen-stdin cannot be combined with --bind".into());
        }
        if options.json_response && !options.stateless {
            return Err("--json-response requires --stateless".into());
        }
        if !options.stateless && options.max_sessions.is_none() {
            return Err("--max-sessions N is required without --stateless".into());
        }
        if options.stateless && options.max_sessions.is_some() {
            return Err("--max-sessions cannot be combined with --stateless".into());
        }

        Ok(options)
    }
}

#[derive(Debug, Clone, Default)]
struct CommonOptions {
    workspace_root: Option<PathBuf>,
    limits: LimitFlags,
}

impl CommonOptions {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, Box<dyn Error>> {
        let mut options = Self::default();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--workspace-root" => {
                    options.workspace_root =
                        Some(PathBuf::from(expect_value(&mut args, "--workspace-root")?))
                }
                "--help" | "-h" => {
                    print_help();
                    std::process::exit(0);
                }
                other => {
                    if !options.limits.read(other, &mut args)? {
                        return Err(format!("unknown stdio option: {other}").into());
                    }
                }
            }
        }
        Ok(options)
    }
}

fn expect_value(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<String, Box<dyn Error>> {
    args.next()
        .ok_or_else(|| format!("missing value for {flag}").into())
}

fn normalize_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

fn print_help() {
    eprintln!(
        "defuddle-mcp\n\n\
Usage:\n  defuddle-mcp [stdio] [limits]\n  defuddle-mcp http [limits] [--bind ADDR | --listen-stdin] [--path PATH] (--max-sessions N | --stateless [--json-response])\n\n\
Modes:\n  stdio   Run the MCP server over stdio (default)\n  http    Run the MCP server over streamable HTTP\n\n\
Options:\n  --workspace-root DIR  Confine fetch_and_save_markdown and search_saved below this directory\n\nLimits (each overrides {LIMITS_FILE} beside the program, read for the values no flag gives):\n  --max-body-bytes N    Bytes of one fetched body or saved file held in memory\n  --max-redirects N     Redirects one fetch follows\n  --max-message-bytes N Bytes of one incoming MCP message held in memory\n  --kept-outcomes N     Outcomes of writes a sessionful server keeps\n  --kept-outcome-bytes N Bytes of one answer kept in an outcome\n\n\
HTTP options:\n  --bind ADDR         Listen address (default: {DEFAULT_BIND})\n  --listen-stdin      Serve an inherited Unix listening socket on stdin\n  --path PATH         HTTP mount path (default: {DEFAULT_PATH})\n  --stateless         Disable sessionful HTTP mode\n  --json-response     Return application/json in stateless mode\n  --max-sessions N    Sessions kept at once; required in sessionful mode, no default\n"
    );
}
