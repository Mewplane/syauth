//! Run the real `syauth pair` binary against a private BlueZ D-Bus peer,
//! without a radio, after the kernel renamed the controller (only `hci1`
//! present).
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use zbus::zvariant::{OwnedObjectPath, OwnedValue};

type Options = HashMap<String, OwnedValue>;

/// How long `pair` may take to reach the observed BlueZ call or exit.
const PAIR_DEADLINE: Duration = Duration::from_secs(10);
/// Poll cadence while waiting for `pair`.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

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
struct Advertising(Arc<AtomicBool>);
#[zbus::interface(name = "org.bluez.LEAdvertisingManager1")]
impl Advertising {
    fn register_advertisement(&self, _path: OwnedObjectPath, _options: Options) {
        self.0.store(true, Ordering::SeqCst);
    }
    fn unregister_advertisement(&self, _path: OwnedObjectPath) {}
}
struct Gatt(Arc<AtomicBool>);
#[zbus::interface(name = "org.bluez.GattManager1")]
impl Gatt {
    fn register_application(&self, _path: OwnedObjectPath, _options: Options) {
        self.0.store(true, Ordering::SeqCst);
    }
    fn unregister_application(&self, _path: OwnedObjectPath) {}
}
struct Agent;
#[zbus::interface(name = "org.bluez.AgentManager1")]
impl Agent {
    fn register_agent(&self, _path: OwnedObjectPath, _capability: String) {}
    fn request_default_agent(&self, _path: OwnedObjectPath) {}
    fn unregister_agent(&self, _path: OwnedObjectPath) {}
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Registrations a fake adapter has received.
struct Registrations {
    gatt: Arc<AtomicBool>,
    advertising: Arc<AtomicBool>,
}

/// Private system bus with a fake `org.bluez` and no adapters yet.
struct FakeBluez {
    _broker: Process,
    address: String,
    bus: zbus::Connection,
}

impl FakeBluez {
    async fn start() -> Self {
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
        let address = address.trim().to_owned();
        let bus = zbus::connection::Builder::address(address.as_str())
            .expect("bus builder")
            .name("org.bluez")
            .expect("name")
            .serve_at("/", zbus::fdo::ObjectManager)
            .expect("objects")
            .serve_at("/org/bluez", Agent)
            .expect("agent")
            .build()
            .await
            .expect("bus");
        Self {
            _broker: broker,
            address,
            bus,
        }
    }

    async fn add_adapter(&self, name: &str) -> Registrations {
        let path = format!("/org/bluez/{name}");
        let registrations = Registrations {
            gatt: Arc::new(AtomicBool::new(false)),
            advertising: Arc::new(AtomicBool::new(false)),
        };
        let server = self.bus.object_server();
        server.at(path.as_str(), Adapter::default()).await.expect("adapter");
        server
            .at(path.as_str(), Advertising(registrations.advertising.clone()))
            .await
            .expect("advertising");
        server.at(path.as_str(), Gatt(registrations.gatt.clone())).await.expect("GATT");
        registrations
    }

    fn pair(&self, bond_dir: &Path, args: &[&str]) -> Process {
        Process(
            Command::new(env!("CARGO_BIN_EXE_syauth"))
                .arg("pair")
                .arg("--bond-dir")
                .arg(bond_dir)
                .args(args)
                .env("DBUS_SYSTEM_BUS_ADDRESS", &self.address)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("syauth pair"),
        )
    }

    /// Run `pair` until it exits and return its stderr; it must fail.
    async fn pair_error(&self, args: &[&str]) -> String {
        let root = tempfile::tempdir().expect("tempdir");
        let mut pair = self.pair(&root.path().join("bonds"), args);
        let status = tokio::time::timeout(PAIR_DEADLINE, async {
            loop {
                if let Some(status) = pair.0.try_wait().expect("wait") {
                    break status;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("pair kept running instead of failing");
        assert!(!status.success(), "pair must fail");
        std::io::read_to_string(pair.0.stderr.take().expect("stderr")).expect("stderr")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn default_adapter_follows_renamed_controller() {
    let bluez = FakeBluez::start().await;
    let hci1 = bluez.add_adapter("hci1").await;
    let root = tempfile::tempdir().expect("tempdir");
    let mut pair = bluez.pair(&root.path().join("bonds"), &[]);
    let stdout = pair.0.stdout.take().expect("stdout");
    let first_line = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).expect("read stdout");
        line
    });
    let first_line = tokio::time::timeout(PAIR_DEADLINE, first_line)
        .await
        .expect("pair printed its adapter")
        .expect("stdout reader");
    assert_eq!(first_line.trim(), "adapter hci1 ready (LE Secure Connections: yes)");
    tokio::time::timeout(PAIR_DEADLINE, async {
        while !(hci1.gatt.load(Ordering::SeqCst) && hci1.advertising.load(Ordering::SeqCst)) {
            if let Some(status) = pair.0.try_wait().expect("wait") {
                let log = std::io::read_to_string(pair.0.stderr.take().expect("stderr")).expect("stderr");
                panic!("pair exited {status} before advertising: {log}");
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("pair registers GATT and advertises on hci1");
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_named_adapter_lists_the_available_ones() {
    let bluez = FakeBluez::start().await;
    let _hci1 = bluez.add_adapter("hci1").await;
    let stderr = bluez.pair_error(&["--adapter", "hci0"]).await;
    assert!(
        stderr.contains(
            "error: bluetooth adapter 'hci0' not found; available adapters: hci1; \
             omit --adapter to use BlueZ's default"
        ),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_adapter_at_all_is_reported() {
    let bluez = FakeBluez::start().await;
    let stderr = bluez.pair_error(&[]).await;
    assert!(stderr.contains("error: no bluetooth adapter found"), "{stderr}");
}
