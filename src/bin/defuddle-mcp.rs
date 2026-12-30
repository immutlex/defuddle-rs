use std::error::Error;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use axum::Router;
use defuddle_rs::mcp::{ClientConnection, DefuddleMcpServer};
use rmcp::{
    ServiceExt,
    transport::{stdio, streamable_http_server::StreamableHttpServerConfig},
};

const DEFAULT_BIND: &str = "127.0.0.1:8080";
const DEFAULT_PATH: &str = "/mcp";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => run_stdio(std::iter::empty()).await?,
        Some("stdio") => run_stdio(args).await?,
        Some("http") => run_http(args).await?,
        Some("--help") | Some("-h") | Some("help") => print_help(),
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
    let server = options
        .workspace_root
        .map(|root| DefuddleMcpServer::with_workspace_root(Some(root)))
        .unwrap_or_else(DefuddleMcpServer::new);
    let running = server.serve(stdio()).await?;
    running.waiting().await?;
    Ok(())
}

async fn run_http(args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let options = HttpOptions::parse(args)?;
    let path = normalize_path(&options.path);

    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(!options.stateless)
        .with_json_response(options.json_response);
    // A limit is given exactly when there are sessions to limit.
    let router = match options.max_sessions {
        Some(max_sessions) => DefuddleMcpServer::streamable_http_router(
            &path,
            config,
            options.workspace_root,
            max_sessions,
        ),
        None => stateless_router(&path, config, options.workspace_root),
    };
    let service = router.into_make_service_with_connect_info::<ClientConnection>();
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
            axum::serve(tokio::net::UnixListener::from_std(listener)?, service).await?;
            return Ok(());
        }
        #[cfg(not(unix))]
        return Err("Unix socket activation is unsupported on this platform".into());
    }

    let bind = options.bind.as_deref().unwrap_or(DEFAULT_BIND);
    let listener = tokio::net::TcpListener::bind(bind).await?;

    eprintln!("defuddle-mcp serving streamable HTTP on http://{bind}{path}");

    axum::serve(listener, service).await?;
    Ok(())
}

/// A server that keeps no sessions.
fn stateless_router(
    path: &str,
    config: StreamableHttpServerConfig,
    workspace_root: Option<PathBuf>,
) -> Router {
    let workspace_root =
        workspace_root.or_else(|| std::env::var_os("DEFUDDLE_WORKSPACE_ROOT").map(PathBuf::from));
    let service =
        DefuddleMcpServer::streamable_http_service_with_workspace_root(config, workspace_root);
    Router::new().nest_service(path, service)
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
                    return Err(format!("unknown http option: {other}").into());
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
                other => return Err(format!("unknown stdio option: {other}").into()),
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
Usage:\n  defuddle-mcp [stdio]\n  defuddle-mcp http [--bind ADDR | --listen-stdin] [--path PATH] (--max-sessions N | --stateless [--json-response])\n\n\
Modes:\n  stdio   Run the MCP server over stdio (default)\n  http    Run the MCP server over streamable HTTP\n\n\
Options:\n  --workspace-root DIR  Confine fetch_and_save_markdown and search_saved below this directory\n\n\
HTTP options:\n  --bind ADDR         Listen address (default: {DEFAULT_BIND})\n  --listen-stdin      Serve an inherited Unix listening socket on stdin\n  --path PATH         HTTP mount path (default: {DEFAULT_PATH})\n  --stateless         Disable sessionful HTTP mode\n  --json-response     Return application/json in stateless mode\n  --max-sessions N    Sessions kept at once; required in sessionful mode, no default\n"
    );
}
