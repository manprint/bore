//! The firewall and the SSH gateway: the same files, whether a tunnel is made
//! with bore or with a stock OpenSSH client.
//!
//! Not on macOS, whose loopback has the address 127.0.0.1 only.
#![cfg(all(feature = "ssh-gateway", unix, not(target_os = "macos")))]

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::{ensure, Context, Result};
use bore_cli::sshgw::{SshGatewayConfig, SSH_DEFAULT_WINDOW_SIZE};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time;

#[path = "support/firewall.rs"]
mod support;

use support::*;

/// Where the names of the jump hosts are.
const JUMP: &str = "ssh.test";
const PASSWORD: &str = "a right password";

/// A server with the gateway on, and the key it accepts from `tester`.
struct Gateway {
    bench: Bench,
    key: PathBuf,
    port: u16,
    _keys: tempfile::TempDir,
}

/// `None` where OpenSSH is not installed.
async fn gateway(files: &[(&str, &str)]) -> Result<Option<Gateway>> {
    gateway_with(files, |_| {}).await
}

async fn gateway_with(
    files: &[(&str, &str)],
    change: impl FnOnce(&mut Setup),
) -> Result<Option<Gateway>> {
    let keys = tempfile::tempdir()?;
    let key = keys.path().join("key");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "tester", "-f"])
        .arg(&key)
        .status()
        .await;
    if made.is_err() || Command::new("ssh").arg("-V").output().await.is_err() {
        eprintln!("WARNING: OpenSSH is not installed: skipping");
        return Ok(None);
    }
    ensure!(made?.success(), "ssh-keygen failed");
    let accepted = keys.path().join("accepted");
    std::fs::create_dir(&accepted)?;
    std::fs::copy(key.with_extension("pub"), accepted.join("tester"))?;
    let passwords = keys.path().join("passwords");
    let hash = bore_cli::sshgw_auth::hash_password(PASSWORD)?;
    std::fs::write(&passwords, format!("someone:{hash}\n"))?;
    let port = free_port().await?;
    let config = SshGatewayConfig {
        port: Some(port),
        host_key_file: keys.path().join("host_key"),
        authorized_keys_dir: Some(accepted),
        passwords_file: Some(passwords),
        banner: None,
        window_size: SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    };
    let bench = Bench::start_with(files, |setup| {
        setup.server = Box::new(|server| {
            server
                .set_ssh_jump_base_domain(Some(JUMP.to_string()))
                .unwrap();
            server.set_ssh_gateway(config).unwrap();
        });
        change(setup);
    })
    .await?;
    web::wait_port(port, true).await;
    Ok(Some(Gateway {
        bench,
        key,
        port,
        _keys: keys,
    }))
}

/// A running `ssh`, killed when dropped.
struct Ssh {
    child: Child,
    said: Arc<Mutex<String>>,
}

impl Gateway {
    /// `ssh`, from the address `from`, with these arguments.
    fn ssh(&self, from: &str, args: &[&str]) -> Result<Ssh> {
        let mut child = self
            .command(from, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let said = Arc::new(Mutex::new(String::new()));
        let (out, err) = (child.stdout.take(), child.stderr.take());
        listen_to(out.context("stdout")?, &said);
        listen_to(err.context("stderr")?, &said);
        Ok(Ssh { child, said })
    }

    fn command(&self, from: &str, args: &[&str]) -> Command {
        let key = self.key.to_str().unwrap_or("");
        self.command_with(&[], from, key, args)
    }

    /// Of an option that is given twice, `ssh` takes the first: `options`.
    fn command_with(&self, options: &[&str], from: &str, key: &str, args: &[&str]) -> Command {
        let mut command = Command::new("ssh");
        command.args(options);
        command.args(["-F", "none", "-b", from, "-p", &self.port.to_string()]);
        for option in [
            "StrictHostKeyChecking=no",
            "UserKnownHostsFile=/dev/null",
            "GlobalKnownHostsFile=/dev/null",
            "IdentitiesOnly=yes",
            "BatchMode=yes",
            "ExitOnForwardFailure=yes",
            "ConnectTimeout=30",
        ] {
            command.args(["-o", option]);
        }
        command.args(["-i", key]);
        command.args(args).kill_on_drop(true);
        command
    }

    /// Expose `service` with `-R spec:127.0.0.1:service`.
    fn expose(&self, spec: &str, service: u16) -> Result<Ssh> {
        let forward = format!("{spec}:{HOME}:{service}");
        self.ssh(HOME, &["-N", "-R", &forward, "tester@127.0.0.1"])
    }
}

fn listen_to(
    mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    said: &Arc<Mutex<String>>,
) {
    let said = said.clone();
    tokio::spawn(async move {
        let mut buf = [0; 1024];
        while let Ok(n @ 1..) = pipe.read(&mut buf).await {
            let text = String::from_utf8_lossy(&buf[..n]);
            said.lock().unwrap().push_str(&text);
        }
    });
}

impl Ssh {
    /// Wait for `text` among what it says.
    async fn says(&self, text: &str) -> Result<()> {
        let said = || self.said.lock().unwrap().clone();
        let wait = async {
            while !said().contains(text) {
                time::sleep(time::Duration::from_millis(20)).await;
            }
        };
        let found = time::timeout(PATIENCE, wait).await;
        found.with_context(|| format!("it never said {text:?} but {:?}", said()))
    }

    async fn ends(&mut self) -> bool {
        time::timeout(PATIENCE, self.child.wait()).await.is_ok()
    }
}

/// `-W`: what the other end of a tunnel through the gateway says first.
async fn through(gateway: &Gateway, from: &str, to: &str) -> Result<(String, String)> {
    let mut ssh = gateway.command(from, &["-W", to, "tester@127.0.0.1"]);
    let output = time::timeout(PATIENCE, ssh.stdin(Stdio::null()).output()).await??;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    Ok((text(&output.stdout), text(&output.stderr)))
}

/// Who is refused does not even learn that there is an SSH server.
#[tokio::test]
async fn control_applies_to_ssh_before_the_banner() -> Result<()> {
    let rules = "allow: [127.0.0.1, country:IT]";
    let Some(gateway) = gateway(&[("control.yml", rules)]).await? else {
        return Ok(());
    };
    // The control port speaks SSH too.
    for port in [gateway.port, gateway.bench.control] {
        let mut french = connect(FRANCE, port).await?;
        let _ = french.write_all(b"SSH-2.0-test\r\n").await;
        let mut said = Vec::new();
        let _ = french.read_to_end(&mut said).await;
        assert!(said.is_empty(), "{:?}", String::from_utf8_lossy(&said));
        let mut italian = connect(ITALY, port).await?;
        italian.write_all(b"SSH-2.0-test\r\n").await?;
        let mut said = [0; 8];
        italian.read_exact(&mut said).await?;
        assert_eq!(&said, b"SSH-2.0-");
    }
    let event = gateway.bench.event("kind=control").await?;
    assert_eq!((&event["ip"], &event["count"]), (&FRANCE.into(), &2.into()));

    // A session ends with its permission, and its tunnels with it.
    let port = free_port().await?;
    let service = echo_service().await?;
    let mut ssh = gateway.expose(&port.to_string(), service)?;
    web::wait_port(port, true).await;
    let mut visitor = connect(FRANCE, port).await?;
    assert!(
        echoes(&mut visitor).await,
        "a visitor of a tunnel is not a client"
    );
    let rules = "allow: [country:IT]";
    gateway.bench.edit("control.yml", rules).await?;
    assert!(ssh.ends().await);
    assert!(closes(&mut visitor).await);
    web::wait_port(port, false).await;
    let mut again = gateway.expose(&port.to_string(), service)?;
    assert!(again.ends().await);
    Ok(())
}

#[tokio::test]
async fn ports_and_vhosts_made_with_ssh_have_the_same_rules() -> Result<()> {
    let port = free_port().await?;
    let file = format!("ports/{port}.yml");
    let files = [
        (&*file, "allow: [country:IT]"),
        ("vhosts/shop.yml", "allow: [country:IT]\nstatus: 404"),
    ];
    let Some(gateway) = gateway(&files).await? else {
        return Ok(());
    };
    let service = echo_service().await?;
    let _ssh = gateway.expose(&port.to_string(), service)?;
    web::wait_port(port, true).await;
    let mut italian = connect(ITALY, port).await?;
    assert!(echoes(&mut italian).await);
    let mut french = connect(FRANCE, port).await?;
    assert!(!echoes(&mut french).await);
    let event = gateway.bench.event(&format!("text={FRANCE}")).await?;
    assert_eq!(event["name"], port.to_string());
    gateway.bench.edit(&file, "allow: [country:FR]").await?;
    assert!(closes(&mut italian).await);
    assert!(echoes(&mut connect(FRANCE, port).await?).await);

    let (service, seen) = site().await?;
    let _ssh = gateway.expose("vhost/shop:0", service)?;
    let bench = &gateway.bench;
    let up = || async { Ok(bench.status(ITALY, Door::Http, "shop", "/").await? == 200) };
    bench.wait_for(up).await?;
    taken(&seen);
    for door in DOORS {
        assert_eq!(bench.status(ITALY, door, "shop", "/").await?, 200);
        assert_eq!(bench.status(FRANCE, door, "shop", "/").await?, 404);
    }
    assert_eq!(taken(&seen).len(), DOORS.len());
    Ok(())
}

/// With `paths`, a port made with SSH takes HTTP requests only too.
#[tokio::test]
async fn a_port_with_paths_made_with_ssh_is_judged_request_by_request() -> Result<()> {
    let port = free_port().await?;
    let file = format!("ports/{port}.yml");
    let rules = "paths: [{ path: /admin, allow: [country:IT], status: 404 }]";
    let Some(gateway) = gateway(&[(&file, rules)]).await? else {
        return Ok(());
    };
    let (service, seen) = site().await?;
    let _ssh = gateway.expose(&port.to_string(), service)?;
    web::wait_port(port, true).await;
    // The first one waits for the parameters that `ssh -N` will never send.
    let mut first = connect(ITALY, port).await?;
    assert_eq!(ask(&mut first, &get("a", "/")).await?.status, 200);
    taken(&seen);
    // Whoever says nothing keeps nobody waiting.
    let mut silent = Vec::new();
    for _ in 0..5 {
        silent.push(connect(FRANCE, port).await?);
    }
    let started = time::Instant::now();
    for (from, path, status) in [
        (ITALY, "/admin", 200),
        (FRANCE, "/admin", 404),
        (FRANCE, "/", 200),
    ] {
        let mut stream = connect(from, port).await?;
        let answer = ask(&mut stream, &get("a", path)).await?;
        assert_eq!(answer.status, status, "{from} {path}");
        if status == 200 {
            let next = ask(&mut stream, &get("a", path)).await?;
            assert_eq!(next.status, status, "{from} {path}");
        }
    }
    assert!(started.elapsed() < time::Duration::from_millis(2500));
    assert_eq!(taken(&seen).len(), 4);
    let mut stream = connect(ITALY, port).await?;
    stream.write_all(b"\x16\x03\x01").await?;
    assert!(closes(&mut stream).await);
    let event = gateway.bench.event("text=not+http").await?;
    assert_eq!(event["ip"], ITALY);
    Ok(())
}

/// Wrong passwords count for a ban; keys that nobody knows do not, since a
/// client offers all it has.
#[tokio::test]
async fn guessing_ssh_passwords_leads_to_a_ban() -> Result<()> {
    let rules = "ban: { after: 3, within: 5m, for: 1h }";
    let Some(gateway) = gateway(&[("control.yml", rules)]).await? else {
        return Ok(());
    };
    let answers = gateway.bench.scratch("answer.sh");
    let login = |from: &'static str, password: &'static str| {
        let script = format!("#!/bin/sh\necho '{password}'\n");
        let (answers, gateway) = (answers.clone(), &gateway);
        async move {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&answers, script)?;
            std::fs::set_permissions(&answers, std::fs::Permissions::from_mode(0o700))?;
            let options = [
                "-oBatchMode=no",
                "-oPreferredAuthentications=password",
                "-oNumberOfPasswordPrompts=1",
            ];
            let mut ssh = gateway.command_with(&options, from, "none", &["someone@127.0.0.1"]);
            ssh.env("SSH_ASKPASS", &answers)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .stdin(Stdio::null());
            let output = time::timeout(PATIENCE, ssh.output()).await??;
            anyhow::Ok(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    };
    for _ in 0..3 {
        let said = login(ITALY, "a wrong password").await?;
        assert!(said.contains("Permission denied"), "{said}");
    }
    let said = login(ITALY, PASSWORD).await?;
    assert!(!said.contains("Permission denied"), "{said}");
    assert!(said.contains("closed") || said.contains("reset"), "{said}");
    let event = gateway.bench.event("outcome=counted").await?;
    assert_eq!(
        (&event["rule"], &event["count"]),
        (&"failed login".into(), &3.into())
    );
    assert_eq!(event["request"], "ssh");
    let event = gateway.bench.event("outcome=blocked").await?;
    assert_eq!(event["rule"], "ban for 1h after 3 in 5m");

    // A key that is not known is not a guess.
    let other = gateway.bench.scratch("other");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&other)
        .status()
        .await?;
    ensure!(made.success(), "ssh-keygen failed");
    for _ in 0..5 {
        let key = other.to_str().context("a path")?;
        let mut ssh = gateway.command_with(&[], FRANCE, key, &["tester@127.0.0.1"]);
        let output = ssh.stdin(Stdio::null()).output().await?;
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(said.contains("Permission denied"), "{said}");
    }
    assert!(gateway
        .bench
        .events(&format!("text={FRANCE}"))
        .await?
        .is_empty());
    Ok(())
}

/// `-R 0`: any port, but not one that has rules of its own.
#[tokio::test]
async fn ssh_is_not_given_a_port_with_its_own_file() -> Result<()> {
    let first = loop {
        let port = free_port().await?;
        if free_port().await? == port + 1 {
            break port;
        }
    };
    let file = format!("ports/{first}.yml");
    let files = [(&*file, "deny: [country:FR]")];
    let change = |setup: &mut Setup| setup.range = first..=first + 1;
    let Some(gateway) = gateway_with(&files, change).await? else {
        return Ok(());
    };
    let service = echo_service().await?;
    let any = gateway.expose("0", service)?;
    any.says(&format!("Allocated port {}", first + 1)).await?;
    let mut none_left = gateway.expose("0", service)?;
    assert!(none_left.ends().await);
    let _asked_for = gateway.expose(&first.to_string(), service)?;
    web::wait_port(first, true).await;
    Ok(())
}

#[tokio::test]
async fn a_secret_tunnel_used_with_ssh_has_the_same_rules() -> Result<()> {
    let files = [("secret/db.yml", "deny: [country:FR]")];
    let Some(gateway) = gateway(&files).await? else {
        return Ok(());
    };
    let service = echo_service().await?;
    let _provider = gateway.expose("secret/db:0", service)?;
    let use_it = |from: &str, port: u16| {
        let forward = format!("{port}:db:1");
        // No `-N`: it is how a message of the server is shown.
        gateway.ssh(from, &["-L", &forward, "tester@127.0.0.1"])
    };
    let (here, there) = (free_port().await?, free_port().await?);
    let _allowed = use_it(ITALY, here)?;
    let refused = use_it(FRANCE, there)?;
    web::wait_port(here, true).await;
    web::wait_port(there, true).await;
    let works = || async { Ok(echoes(&mut connect(HOME, here).await?).await) };
    gateway.bench.wait_for(works).await?;
    let mut open = connect(HOME, here).await?;
    assert!(echoes(&mut open).await);
    assert!(!echoes(&mut connect(HOME, there).await?).await);
    refused.says("does not let you reach 'db'").await?;
    let event = gateway.bench.event("kind=secret&outcome=blocked").await?;
    assert_eq!(
        (&event["ip"], &event["request"]),
        (&FRANCE.into(), &"ssh -L".into())
    );

    gateway.bench.edit("secret/db.yml", "deny: [any]").await?;
    assert!(closes(&mut open).await);
    assert!(!echoes(&mut connect(HOME, here).await?).await);
    Ok(())
}

/// Someone who may not use a jump host is told what is told about one that does
/// not exist.
#[tokio::test]
async fn a_jump_host_lets_in_only_who_its_file_allows() -> Result<()> {
    let files = [("jump/office.yml", "allow: [country:IT]")];
    let Some(gateway) = gateway(&files).await? else {
        return Ok(());
    };
    let service = greeter().await?;
    let _provider = gateway.expose(&format!("jump/office:{service}"), service)?;
    let target = format!("office.{JUMP}:{service}");
    let up = || async { Ok(through(&gateway, ITALY, &target).await?.0 == "welcome") };
    gateway.bench.wait_for(up).await?;
    let (said, refusal) = through(&gateway, FRANCE, &target).await?;
    assert_eq!(said, "");
    let nowhere = format!("nowhere.{JUMP}:{service}");
    let (_, missing) = through(&gateway, FRANCE, &nowhere).await?;
    let last = |text: &str| text.trim().lines().last().unwrap_or_default().to_string();
    assert!(refusal.contains("open failed"), "{refusal}");
    assert_eq!(last(&refusal), last(&missing));
    let event = gateway.bench.event("kind=jump").await?;
    assert_eq!(event["name"], "office");
    assert_eq!(event["request"], "ssh -J, user 'tester'");

    // Open sessions follow the file.
    let mut open = gateway.command(ITALY, &["-W", &target, "tester@127.0.0.1"]);
    let mut open = open.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut said = [0; 7];
    let stdout = open.stdout.as_mut().context("stdout")?;
    stdout.read_exact(&mut said).await?;
    let rules = "allow: [country:US]";
    gateway.bench.edit("jump/office.yml", rules).await?;
    let ended = time::timeout(PATIENCE, open.wait()).await;
    assert!(ended.is_ok(), "the session is cut");
    Ok(())
}

/// A service that speaks first, and then waits.
async fn greeter() -> Result<u16> {
    let listener = tokio::net::TcpListener::bind((HOME, 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                stream.write_all(b"welcome").await?;
                while stream.read(&mut [0; 64]).await? > 0 {}
                anyhow::Ok(())
            });
        }
    });
    Ok(port)
}
