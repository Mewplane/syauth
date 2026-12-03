//! Exercise controller removal through the real daemon and a private BlueZ bus.
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use syauth_core::{Bond, BondStatus, BondStore, peer_id_from_pubkey};
use syauth_presenced::{Request, Response, read_frame, write_frame};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

type Options = HashMap<String, OwnedValue>;

#[derive(Default)]
struct Adapter {
    powered: bool,
    discoverable: bool,
    pairable: bool,
}
#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    #[zbus(property)]
    fn powered(&self) -> bool {
        self.powered
    }
    #[zbus(property)]
    fn set_powered(&mut self, value: bool) {
        self.powered = value;
    }
    #[zbus(property)]
    fn discoverable(&self) -> bool {
        self.discoverable
    }
    #[zbus(property)]
    fn set_discoverable(&mut self, value: bool) {
        self.discoverable = value;
    }
    #[zbus(property)]
    fn pairable(&self) -> bool {
        self.pairable
    }
    #[zbus(property)]
    fn set_pairable(&mut self, value: bool) {
        self.pairable = value;
    }
}
struct Advertising(Arc<AtomicU8>);
#[zbus::interface(name = "org.bluez.LEAdvertisingManager1")]
impl Advertising {
    fn register_advertisement(&self, _path: OwnedObjectPath, _options: Options) {
        self.0.store(1, Ordering::SeqCst);
    }
    fn unregister_advertisement(&self, _path: OwnedObjectPath) {
        self.0.store(0, Ordering::SeqCst);
    }
    #[zbus(property)]
    fn active_instances(&self) -> u8 {
        self.0.load(Ordering::SeqCst)
    }
}
struct Gatt;
#[zbus::interface(name = "org.bluez.GattManager1")]
impl Gatt {
    fn register_application(&self, _path: OwnedObjectPath, _options: Options) {}
    fn unregister_application(&self, _path: OwnedObjectPath) {}
}
/// Counts agent registrations so a test can prove the daemon never pairs.
struct Agent(Arc<AtomicU8>);
#[zbus::interface(name = "org.bluez.AgentManager1")]
impl Agent {
    fn register_agent(&self, _path: OwnedObjectPath, _capability: String) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn request_default_agent(&self, _path: OwnedObjectPath) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn unregister_agent(&self, _path: OwnedObjectPath) {}
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn add_adapter(bus: &zbus::Connection, name: &str) -> Arc<AtomicU8> {
    let path = format!("/org/bluez/{name}");
    let active = Arc::new(AtomicU8::new(0));
    bus.object_server().at(path.as_str(), Adapter::default()).await.expect("adapter");
    bus.object_server()
        .at(path.as_str(), Advertising(active.clone()))
        .await
        .expect("advertising");
    bus.object_server().at(path.as_str(), Gatt).await.expect("GATT");
    active
}

async fn status(socket: &std::path::Path) -> Option<Response> {
    let mut stream = tokio::net::UnixStream::connect(socket).await.ok()?;
    write_frame(&mut stream, &Request::Status).await.ok()?;
    read_frame(&mut stream).await.ok()
}

/// Write one active bond and its key under `root`. Returns the peer id.
fn write_bond(root: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).expect("private bond directory");
    let pubkey = [0xAC; 32];
    let peer_id = peer_id_from_pubkey(&pubkey);
    let mut bonds = BondStore::empty();
    bonds
        .add(Bond {
            peer_id: peer_id.clone(),
            pubkey,
            name: "phone".into(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            status: BondStatus::Bonded,
        })
        .expect("bond");
    bonds.save(&root.join("bonds.toml")).expect("save bond");
    std::fs::create_dir(root.join("keys")).expect("keys dir");
    std::fs::write(root.join("keys").join(format!("{peer_id}.bin")), [0xAB; 32]).expect("key");
    peer_id
}

/// A private D-Bus broker that owns `org.bluez`, with the agent manager
/// counting registrations into `agents`.
struct MockBluez {
    _broker: Process,
    address: String,
    bus: zbus::Connection,
    agents: Arc<AtomicU8>,
}

async fn start_bluez() -> MockBluez {
    let mut broker = Process(
        Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("private D-Bus"),
    );
    let mut address = String::new();
    BufReader::new(broker.0.stdout.take().expect("bus address"))
        .read_line(&mut address)
        .expect("read address");
    let agents = Arc::new(AtomicU8::new(0));
    let address = address.trim().to_owned();
    let bus = zbus::connection::Builder::address(address.as_str())
        .expect("bus builder")
        .name("org.bluez")
        .expect("name")
        .serve_at("/", zbus::fdo::ObjectManager)
        .expect("objects")
        .serve_at("/org/bluez", Agent(agents.clone()))
        .expect("agent")
        .build()
        .await
        .expect("bus");
    MockBluez {
        _broker: broker,
        address,
        bus,
        agents,
    }
}

fn spawn_daemon(root: &std::path::Path, bus_address: &str) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_syauth-presenced"))
            .arg("--socket")
            .arg(root.join("auth.sock"))
            .arg("--pidfile")
            .arg(root.join("pid"))
            .arg("--bonds-file")
            .arg(root.join("bonds.toml"))
            .arg("--keys-dir")
            .arg(root.join("keys"))
            .arg("--audit-log")
            .arg(root.join("audit.log"))
            .env("DBUS_SYSTEM_BUS_ADDRESS", bus_address)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("daemon"),
    )
}

/// Wait until the daemon reports a healthy transport; fail with its log if it exits.
async fn wait_transport_ready(daemon: &mut Process, socket: &std::path::Path) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                status(socket).await,
                Some(Response::Status {
                    transport_ready: Some(true),
                    ..
                })
            ) {
                break;
            }
            if let Some(code) = daemon.0.try_wait().expect("wait") {
                let output = daemon.0.stderr.take().expect("stderr");
                let log = std::io::read_to_string(output).expect("log");
                panic!("daemon exited {code}: {log}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("transport ready");
}

#[tokio::test]
async fn removed_controller_exits_and_relaunch_advertises_on_replacement() {
    let root = tempfile::tempdir().expect("tempdir");
    let peer_id = write_bond(root.path());
    let bonds_file = root.path().join("bonds.toml");
    let original_bonds = std::fs::read(&bonds_file).expect("original bond bytes");
    let key_path = root.path().join("keys").join(format!("{peer_id}.bin"));
    let bluez = start_bluez().await;
    let bus = &bluez.bus;
    let active = add_adapter(bus, "hci0").await;
    let socket = root.path().join("auth.sock");
    let spawn = || spawn_daemon(root.path(), &bluez.address);
    let mut daemon = spawn();
    wait_transport_ready(&mut daemon, &socket).await;
    assert_eq!(active.load(Ordering::SeqCst), 1);
    bus.object_server()
        .remove::<Adapter, _>("/org/bluez/hci0")
        .await
        .expect("remove controller");
    bus.object_server()
        .remove::<Advertising, _>("/org/bluez/hci0")
        .await
        .expect("remove advertising");
    bus.object_server().remove::<Gatt, _>("/org/bluez/hci0").await.expect("remove GATT");
    let replacement = add_adapter(bus, "hci1").await;
    let code = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(code) = daemon.0.try_wait().expect("wait") {
                break code;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("transport failure exits for systemd restart");
    assert!(!code.success());
    assert!(!socket.exists(), "failed daemon cleans its RPC socket");
    let mut replacement_daemon = spawn();
    wait_transport_ready(&mut replacement_daemon, &socket).await;
    assert_eq!(replacement.load(Ordering::SeqCst), 1);
    let Some(Response::Status { peers, .. }) = status(&socket).await else {
        panic!("replacement status")
    };
    assert_eq!(peers[0].peer_id, peer_id, "recovery hydrates the existing bond");
    assert_eq!(std::fs::read(bonds_file).expect("bond"), original_bonds);
    assert_eq!(std::fs::read(key_path).expect("key"), [0xAB; 32]);
}

/// Pairing belongs to `syauth pair` (SPEC T-004): the daemon registers
/// no BlueZ agent, leaves the adapter's pairable and discoverable state
/// alone, and withdraws its advertisement once no bonded peer is left,
/// while its transport stays healthy.
#[tokio::test]
async fn daemon_never_pairs_and_stops_advertising_without_bonded_peers() {
    let root = tempfile::tempdir().expect("tempdir");
    let peer_id = write_bond(root.path());
    let bluez = start_bluez().await;
    let active = add_adapter(&bluez.bus, "hci0").await;
    let socket = root.path().join("auth.sock");
    let mut daemon = spawn_daemon(root.path(), &bluez.address);
    wait_transport_ready(&mut daemon, &socket).await;
    assert_eq!(active.load(Ordering::SeqCst), 1, "a bonded peer is advertised");

    assert_eq!(
        bluez.agents.load(Ordering::SeqCst),
        0,
        "the daemon must not register a pairing agent"
    );
    let adapter = bluez
        .bus
        .object_server()
        .interface::<_, Adapter>("/org/bluez/hci0")
        .await
        .expect("adapter interface");
    let state = adapter.get().await;
    assert!(
        !state.pairable && !state.discoverable,
        "the daemon must not make the adapter pairable or discoverable"
    );
    drop(state);

    let bonds_file = root.path().join("bonds.toml");
    let mut bonds = BondStore::load(&bonds_file).expect("load bonds");
    bonds.mark_revoked(&peer_id, "test").expect("revoke");
    bonds.save(&bonds_file).expect("save bonds");
    let pid = nix::unistd::Pid::from_raw(i32::try_from(daemon.0.id()).expect("pid fits"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGHUP).expect("SIGHUP");
    tokio::time::timeout(Duration::from_secs(5), async {
        while active.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("daemon withdraws its advertisement after the last bond is revoked");

    // The transport health check runs every two seconds. An idle daemon
    // must pass it rather than exit for a systemd restart.
    let observed_until = tokio::time::Instant::now() + Duration::from_millis(2_500);
    while tokio::time::Instant::now() < observed_until {
        assert!(daemon.0.try_wait().expect("wait").is_none(), "idle daemon exited");
        assert_eq!(active.load(Ordering::SeqCst), 0, "daemon advertised without a bonded peer");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let Some(Response::Status {
        transport_ready, peers, ..
    }) = status(&socket).await
    else {
        panic!("idle daemon status")
    };
    assert_eq!(transport_ready, Some(true));
    assert!(peers.is_empty());
    assert_eq!(bluez.agents.load(Ordering::SeqCst), 0);
}
