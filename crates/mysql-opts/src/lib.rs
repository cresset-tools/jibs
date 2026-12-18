//! How jibs reaches MySQL from a connection URL, the way the `mysql`
//! command-line client does:
//!
//! - `?socket=/path` connects to that Unix socket.
//! - `localhost` without a port connects to the local server's Unix socket:
//!   the one named by `MYSQL_UNIX_PORT`, else by the `[client]` option files
//!   (`my_print_defaults client`); when neither names one, the first of the
//!   usual paths that exists. A named socket that doesn't exist is an error,
//!   as is finding none: never a TCP connection, or another server's socket.
//! - `localhost:<port>` (or `?port=`) is TCP to `127.0.0.1:<port>`, as in
//!   MariaDB's client:
//!   with a port, the server is a tunnel or a container, not the local one.
//!   `localhost` is not looked up, as it may resolve to `::1` only.
//! - Any other host is TCP.
//!
//! TCP stays TCP: the mysql crate's `prefer_socket`, which switches to the
//! server's `@@socket` path when that exists on this machine, could land on a
//! different server than the port names. Setting up the TCP connection gives
//! up after 10 seconds unless the URL sets `tcp_connect_timeout_ms` (the host
//! name lookup before it is not included).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use mysql::{Opts, OptsBuilder};

/// Where MySQL packages put the server's socket: Debian and Ubuntu, other
/// systemd distributions, Red Hat, and the upstream default.
const USUAL_SOCKETS: &[&str] = &[
    "/var/run/mysqld/mysqld.sock",
    "/run/mysqld/mysqld.sock",
    "/var/lib/mysql/mysql.sock",
    "/tmp/mysql.sock",
];

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Connection options for a jibs MySQL URL. The error is a message for the
/// user.
pub fn opts(url: &str) -> Result<Opts, String> {
    let opts = Opts::from_url(url).map_err(|e| format!("Invalid MySQL URL: {e}"))?;
    let explicit_port = url::Url::parse(url)
        .is_ok_and(|u| u.port().is_some() || u.query_pairs().any(|(key, _)| key == "port"));
    let is_localhost = opts.get_ip_or_hostname().eq_ignore_ascii_case("localhost");
    let builder = OptsBuilder::from_opts(opts.clone());

    if opts.get_socket().is_some() {
        return Ok(opts);
    }
    if is_localhost && !explicit_port {
        let socket = local_socket()?;
        return Ok(builder.socket(Some(socket.display().to_string())).into());
    }

    let mut builder = builder.prefer_socket(false);
    if is_localhost {
        builder = builder.ip_or_hostname(Some("127.0.0.1"));
    }
    if opts.get_tcp_connect_timeout().is_none() {
        builder = builder.tcp_connect_timeout(Some(TCP_CONNECT_TIMEOUT));
    }
    Ok(builder.into())
}

/// The local server's socket, found once per process.
fn local_socket() -> Result<PathBuf, String> {
    static SOCKET: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    SOCKET
        .get_or_init(|| {
            find_socket(
                std::env::var_os("MYSQL_UNIX_PORT").map(PathBuf::from),
                option_file_socket(),
                USUAL_SOCKETS,
                is_socket,
            )
        })
        .clone()
}

/// The socket in the `mysql` client's order of precedence: the one
/// `MYSQL_UNIX_PORT` names, else the option files' (and nothing else when one
/// is named: a server that is down must not be swapped for another), else the
/// first of the usual paths that is a socket.
fn find_socket(
    env: Option<PathBuf>,
    option_files: Option<PathBuf>,
    usual: &[&str],
    is_socket: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let named = env
        .map(|p| (p, "MYSQL_UNIX_PORT"))
        .or(option_files.map(|p| (p, "[client] socket")));
    if let Some((path, from)) = named {
        return if is_socket(&path) {
            Ok(path)
        } else {
            Err(format!(
                "the MySQL socket for localhost, {} ({from}), is not a socket; \
                 is the server running? Add ?socket=/path/to/mysqld.sock for another, \
                 or use 127.0.0.1 for TCP",
                path.display()
            ))
        };
    }
    if let Some(path) = usual.iter().map(PathBuf::from).find(|p| is_socket(p)) {
        return Ok(path);
    }
    Err(format!(
        "no MySQL socket for localhost (tried {}); add ?socket=/path/to/mysqld.sock, \
         or use 127.0.0.1 for TCP",
        usual.join(", ")
    ))
}

/// `socket` from the `[client]` section of the option files, as the `mysql`
/// client reads them (includes and `~/.my.cnf` too), when MySQL's
/// `my_print_defaults` is installed.
fn option_file_socket() -> Option<PathBuf> {
    let output = std::process::Command::new("my_print_defaults")
        .arg("client")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_print_defaults(&String::from_utf8_lossy(&output.stdout))
}

/// The last `--socket=` in `my_print_defaults` output: later files win.
fn parse_print_defaults(output: &str) -> Option<PathBuf> {
    output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("--socket="))
        .filter(|path| !path.is_empty())
        .last()
        .map(PathBuf::from)
}

#[cfg(unix)]
fn is_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

#[cfg(not(unix))]
fn is_socket(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp(url: &str) -> (String, u16, bool, Option<Duration>) {
        let opts = opts(url).unwrap();
        assert!(opts.get_socket().is_none(), "{url} should be TCP");
        (
            opts.get_ip_or_hostname().to_string(),
            opts.get_tcp_port(),
            opts.get_prefer_socket(),
            opts.get_tcp_connect_timeout(),
        )
    }

    #[test]
    fn localhost_with_a_port_is_tcp_to_ipv4_loopback() {
        assert_eq!(
            tcp("mysql://u:p@localhost:3308/db"),
            ("127.0.0.1".into(), 3308, false, Some(TCP_CONNECT_TIMEOUT))
        );
    }

    #[test]
    fn other_hosts_are_tcp_without_switching_to_a_socket() {
        assert_eq!(
            tcp("mysql://u:p@mysqlmaster/db"),
            ("mysqlmaster".into(), 3306, false, Some(TCP_CONNECT_TIMEOUT))
        );
        assert_eq!(tcp("mysql://u:p@127.0.0.1/db").0, "127.0.0.1");
    }

    #[test]
    fn the_url_connect_timeout_wins() {
        let (_, _, _, timeout) = tcp("mysql://u:p@db.example:3306/db?tcp_connect_timeout_ms=2500");
        assert_eq!(timeout, Some(Duration::from_millis(2500)));
    }

    #[test]
    fn an_explicit_socket_is_kept() {
        let opts = opts("mysql://u:p@localhost/db?socket=%2Ftmp%2Fother.sock").unwrap();
        assert_eq!(opts.get_socket(), Some("/tmp/other.sock"));
    }

    #[test]
    fn sockets_are_tried_in_the_mysql_clients_order() {
        let exists = |names: &'static [&'static str]| {
            move |p: &Path| names.iter().any(|n| p == Path::new(n))
        };
        let env = Some(PathBuf::from("/env.sock"));
        let file = Some(PathBuf::from("/file.sock"));
        let usual = &["/a.sock", "/b.sock"];

        let all = exists(&["/env.sock", "/file.sock", "/a.sock"]);
        assert_eq!(find_socket(env.clone(), file.clone(), usual, all), Ok("/env.sock".into()));
        assert_eq!(find_socket(None, file.clone(), usual, all), Ok("/file.sock".into()));
        let second_usual = exists(&["/b.sock"]);
        assert_eq!(find_socket(None, None, usual, second_usual), Ok("/b.sock".into()));
    }

    #[test]
    fn a_named_socket_is_never_swapped_for_another() {
        let usual_only = |p: &Path| p == Path::new("/a.sock");
        let err = find_socket(Some("/env.sock".into()), None, &["/a.sock"], usual_only).unwrap_err();
        assert!(err.contains("/env.sock (MYSQL_UNIX_PORT)"), "{err}");
        let err = find_socket(None, Some("/file.sock".into()), &["/a.sock"], usual_only).unwrap_err();
        assert!(err.contains("/file.sock ([client] socket)"), "{err}");
    }

    #[test]
    fn no_socket_lists_what_was_tried() {
        let err = find_socket(None, None, &["/a.sock", "/b.sock"], |_| false).unwrap_err();
        assert!(err.contains("tried /a.sock, /b.sock"), "{err}");
        assert!(err.contains("127.0.0.1"), "{err}");
    }

    #[test]
    fn a_port_in_the_query_is_explicit_too() {
        assert_eq!(
            tcp("mysql://u:p@localhost/db?port=3308"),
            ("127.0.0.1".into(), 3308, false, Some(TCP_CONNECT_TIMEOUT))
        );
    }

    #[test]
    fn print_defaults_last_socket_wins() {
        let out = "--user=app\n--socket=/var/run/mysqld/mysqld.sock\n--socket=/data/mysql.sock\n";
        assert_eq!(parse_print_defaults(out), Some("/data/mysql.sock".into()));
        assert_eq!(parse_print_defaults("--user=app\n"), None);
    }
}
