//! Two VMs, `vm1` and `vm2`, each a qemu in a container (README.md, How they
//! run). The containers are removed when `Vms` is dropped, and by the
//! watchdog of testcontainers on Ctrl-C.

use std::cell::Cell;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{OnceLock, PoisonError, RwLock};
use std::thread::sleep;
use std::time::{Duration, Instant};

use libtest_mimic::Failed;
use tempfile::TempDir;
use testcontainers::bollard::models::{DeviceMapping, PortBinding};
use testcontainers::core::{AccessMode, IntoContainerPort, Mount, WaitFor};
use testcontainers::runners::{SyncBuilder, SyncRunner};
use testcontainers::{Container, GenericBuildableImage, GenericImage, ImageExt};

use crate::{Access, Test};

thread_local! {
    /// Whether the test on this thread runs alone, set by `Vms::run_test`.
    static ALONE: Cell<bool> = const { Cell::new(false) };
}

pub(crate) const TARGET: &str = "x86_64-unknown-linux-musl";
pub(crate) const NAMES: [&str; 2] = ["vm1", "vm2"];

pub(crate) struct Vms {
    /// The repository's root.
    pub(crate) root: PathBuf,
    pub(crate) bin: PathBuf,
    pub(crate) version: String,
    ssh_config: PathBuf,
    /// Whether the scenario is built. A test that only reads holds it for
    /// reading, one that runs alone for writing (README.md, How they are
    /// written).
    scenario: RwLock<bool>,
    /// Why a change could not be undone: every test from then on fails.
    left_changed: OnceLock<String>,
    containers: Vec<Container<GenericImage>>,
    _work: TempDir,
}

impl Vms {
    pub(crate) fn boot(os: &str) -> Result<Self, String> {
        let root = repository();
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let url = image_url(os)?;
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))
            .ok_or("neither XDG_CACHE_HOME nor HOME set")?
            .join("parity-vm");
        fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
        let image = format!("{os}.qcow2");
        download_image(&url, &cache.join(&image))?;

        let bin = if let Some(bin) = prebuilt("PARITY_E2E_BIN") {
            bin
        } else {
            run(Command::new("cargo")
                .args(["build", "--release", "--locked", "--target", TARGET])
                .current_dir(&root))?;
            root.join("target").join(TARGET).join("release/parity")
        };
        let version = run(Command::new(&bin).arg("--version"))?
            .trim()
            .trim_start_matches("parity ")
            .to_owned();

        let runner = match std::env::var("PARITY_E2E_IMAGE") {
            Ok(image) if !image.is_empty() => {
                let (name, tag) = image.split_once(':').unwrap_or((&image, "latest"));
                GenericImage::new(name, tag)
            }
            _ => GenericBuildableImage::new("parity-vm-runner", "latest")
                .with_dockerfile(here.join("Dockerfile"))
                .build_image()
                .map_err(|e| format!("building the runner image: {e}"))?,
        };

        let work = tempfile::tempdir().map_err(|e| e.to_string())?;
        let key = work.path().join("key");
        run(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key))?;
        let public_key =
            fs::read_to_string(key.with_extension("pub")).map_err(|e| e.to_string())?;

        let mut ssh_config = String::new();
        let mut containers = Vec::new();
        for vm in NAMES {
            let container = start_vm(&runner, vm, &image, &cache, &public_key)?;
            let port = container
                .get_host_port_ipv4(2222.tcp())
                .map_err(|e| e.to_string())?;
            write!(
                ssh_config,
                "Host {vm}\n  HostName 127.0.0.1\n  Port {port}\n  User tester\n  \
                 IdentityFile {key}\n  IdentitiesOnly yes\n  StrictHostKeyChecking no\n  \
                 UserKnownHostsFile /dev/null\n  LogLevel ERROR\n  ConnectTimeout 5\n",
                key = key.display()
            )
            .expect("writing to a String");
            containers.push(container);
        }
        let ssh_config_path = work.path().join("ssh_config");
        fs::write(&ssh_config_path, ssh_config).map_err(|e| e.to_string())?;

        let vms = Self {
            root,
            bin,
            scenario: RwLock::new(false),
            left_changed: OnceLock::new(),
            version,
            ssh_config: ssh_config_path,
            containers,
            _work: work,
        };
        for (vm, container) in NAMES.iter().zip(&vms.containers) {
            vms.wait_for(vm, container)?;
            vms.install_parity(vm)?;
            let kernel = vms.ssh(vm, "uname -r").map_err(|e| message(&e))?;
            eprintln!("{vm}: {os}, Linux {}", kernel.trim());
        }
        Ok(vms)
    }

    pub(crate) fn ssh_config(&self) -> &Path {
        &self.ssh_config
    }

    /// Copies FILES to DIR on VM, as the ssh config's user.
    pub(crate) fn copy(&self, vm: &str, files: &[PathBuf], dir: &str) -> Result<(), Failed> {
        run(Command::new("scp")
            .args(["-q", "-F"])
            .arg(&self.ssh_config)
            .args(files)
            .arg(format!("{vm}:{dir}")))?;
        Ok(())
    }

    /// Runs SCRIPT as the user of the ssh config (`tester`, or the user in
    /// TARGET such as `root@vm1`) and returns its stdout.
    pub(crate) fn ssh(&self, target: &str, script: &str) -> Result<String, Failed> {
        self.ssh_with_input(target, script, "")
    }

    pub(crate) fn root(&self, vm: &str, script: &str) -> Result<String, Failed> {
        self.ssh(&format!("root@{vm}"), script)
    }

    pub(crate) fn root_with_input(
        &self,
        vm: &str,
        script: &str,
        input: &str,
    ) -> Result<String, Failed> {
        self.ssh_with_input(&format!("root@{vm}"), script, input)
    }

    pub(crate) fn ssh_with_input(
        &self,
        target: &str,
        script: &str,
        input: &str,
    ) -> Result<String, Failed> {
        let mut child = Command::new("ssh")
            .arg("-F")
            .arg(&self.ssh_config)
            .args([target, script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .expect("piped")
            .write_all(input.as_bytes())?;
        let out = child.wait_with_output()?;
        check(&format!("ssh {target} {script}"), &out).map_err(Failed::from)
    }

    /// Runs TEST with what ACCESS asks for: tests that only read run at the
    /// same time, the others alone.
    pub(crate) fn run_test(&self, access: Access, test: Test) -> Result<(), Failed> {
        let scenario = match access {
            Access::Reads | Access::Alone => None,
            Access::ReadsScenario => Some(true),
            Access::AloneWithoutScenario => Some(false),
        };
        if matches!(access, Access::Alone | Access::AloneWithoutScenario) {
            let mut built = self
                .scenario
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            self.unchanged()?;
            if let Some(want) = scenario {
                self.set_scenario(&mut built, want)?;
            }
            ALONE.set(true);
            // Processes left by this test or by any before it.
            return test(self)
                .and_then(|()| self.unchanged())
                .and_then(|()| self.no_processes_left());
        }
        loop {
            let built = self.scenario.read().unwrap_or_else(PoisonError::into_inner);
            if scenario.is_none_or(|want| *built == want) {
                self.unchanged()?;
                ALONE.set(false);
                return test(self);
            }
            drop(built);
            let mut built = self
                .scenario
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            self.set_scenario(&mut built, scenario.unwrap_or_default())?;
        }
    }

    fn unchanged(&self) -> Result<(), Failed> {
        match self.left_changed.get() {
            Some(e) => Err(e.clone().into()),
            None => Ok(()),
        }
    }

    /// Runs SETUP as root on VM now, and UNDO when the guard is dropped, also
    /// if the test fails. Only in a test that runs alone.
    pub(crate) fn change<'a>(
        &'a self,
        vm: &'a str,
        setup: &str,
        undo: impl Into<String>,
    ) -> Result<Change<'a>, Failed> {
        if !ALONE.get() {
            return Err(
                "vms.change in a test that does not run alone: declare it Access::Alone".into(),
            );
        }
        let change = Change {
            vms: self,
            vm,
            undo: undo.into(),
        };
        self.root(vm, setup)?;
        Ok(change)
    }

    /// Builds the scenario of the expected reports (`scenario.sh`) on both
    /// VMs, or removes it, so that both VMs are as installed.
    fn set_scenario(&self, built: &mut bool, want: bool) -> Result<(), Failed> {
        if *built == want {
            return Ok(());
        }
        if want {
            // Half-built is cleaned up when it is removed.
            *built = true;
            let script = include_str!("../scenario.sh");
            self.root_with_input("vm1", "bash -s a", script)?;
            self.root_with_input("vm2", "bash -s b", script)?;
        } else {
            // dpkg keeps its database from before the purge, with the
            // scenario's packages, in status-old.
            for vm in NAMES {
                self.root(
                    vm,
                    "rm -rf /scenario /etc/ssh/ssh_host_scenario_key /root/.ssh/id_scenario \
                        /etc/ssl/private/scenario.key &&
                    dpkg --purge parity-scenario parity-scenario-app parity-scenario-conf \
                        parity-scenario-rc parity-scenario-hold parity-scenario-half >/dev/null 2>&1 &&
                    cp /var/lib/dpkg/status /var/lib/dpkg/status-old",
                )?;
            }
            *built = false;
        }
        Ok(())
    }

    /// No process of parity is left on either VM.
    pub(crate) fn no_processes_left(&self) -> Result<(), Failed> {
        for vm in NAMES {
            let processes = self.root(vm, "ps -eo pid,user,args")?;
            let left: Vec<_> = processes
                .lines()
                .filter(|line| {
                    line.split_whitespace()
                        .nth(2)
                        .is_some_and(|program| program.ends_with("parity"))
                })
                .collect();
            if !left.is_empty() {
                return Err(format!("processes left on {vm}:\n{}", left.join("\n")).into());
            }
        }
        Ok(())
    }

    fn wait_for(&self, vm: &str, container: &Container<GenericImage>) -> Result<(), String> {
        eprintln!("waiting for {vm}");
        // A deadline, not a count of tries: one try can take seconds.
        let deadline = Instant::now() + Duration::from_secs(600);
        while Instant::now() < deadline {
            if self
                .ssh(vm, "test -f /var/lib/cloud/instance/boot-finished")
                .is_ok()
            {
                return Ok(());
            }
            sleep(Duration::from_secs(1));
        }
        let console = container.stdout_to_vec().unwrap_or_default();
        let console = String::from_utf8_lossy(&console);
        let tail: Vec<_> = console.lines().rev().take(30).collect();
        Err(format!(
            "{vm} did not come up; its console ended with:\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ))
    }

    /// Owned by root: the CLI refuses a binary that other users can change.
    fn install_parity(&self, vm: &str) -> Result<(), String> {
        self.copy(vm, std::slice::from_ref(&self.bin), "/tmp/parity")
            .map_err(|e| message(&e))?;
        self.ssh(
            vm,
            r#"echo testerpw | sudo -S -p "" sh -c "
                install -o root -g root -m 0755 /tmp/parity /usr/local/bin/parity &&
                install -o root -g root -m 0600 ~tester/.ssh/authorized_keys /root/.ssh/authorized_keys""#,
        )
        .map_err(|e| message(&e))?;
        Ok(())
    }
}

pub(crate) struct Change<'a> {
    vms: &'a Vms,
    vm: &'a str,
    undo: String,
}

impl Drop for Change<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.vms.root(self.vm, &self.undo) {
            let e = format!("undoing a change on {} failed: {}", self.vm, message(&e));
            eprintln!("{e}");
            let _ = self.vms.left_changed.set(e);
        }
    }
}

/// Does not wait until the VM is up. cloud-init's `NoCloud` data source reads
/// the seed from an ISO labelled cidata. `tester` can use sudo, `nosudo`
/// cannot, root's password is for su. The disk and the seed stay in the
/// container, so removing it leaves nothing behind.
fn start_vm(
    runner: &GenericImage,
    vm: &str,
    image: &str,
    cache: &Path,
    public_key: &str,
) -> Result<Container<GenericImage>, String> {
    let key = public_key.trim();
    let user_data = format!(
        "#cloud-config
users:
  - name: tester
    groups: sudo
    shell: /bin/bash
    lock_passwd: false
    ssh_authorized_keys:
      - {key}
  - name: nosudo
    shell: /bin/bash
    lock_passwd: false
    ssh_authorized_keys:
      - {key}
chpasswd:
  list: |
    tester:testerpw
    nosudo:nosudopw
    root:rootpw
  expire: false
"
    );
    let script = format!(
        "qemu-img create -q -f qcow2 -F qcow2 -b /cache/{image} /vm.qcow2 8G
        genisoimage -quiet -output /seed.iso -volid cidata -joliet -rock /seed
        exec qemu-system-x86_64 -enable-kvm -cpu host -m 1024 -smp 2 \
            -drive file=/vm.qcow2,if=virtio \
            -drive file=/seed.iso,if=virtio,format=raw \
            -nic user,model=virtio-net-pci,hostfwd=tcp::2222-:22 \
            -display none -serial stdio -monitor none"
    );
    runner
        .clone()
        .with_exposed_port(2222.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_cmd(["sh", "-euc", &script])
        .with_mount(
            Mount::bind_mount(cache.to_string_lossy(), "/cache")
                .with_access_mode(AccessMode::ReadOnly),
        )
        .with_copy_to("/seed/user-data", user_data.into_bytes())
        .with_copy_to(
            "/seed/meta-data",
            format!("instance-id: {vm}\n").into_bytes(),
        )
        // The VMs have known passwords: their ssh only on the loopback.
        .with_host_config_modifier(|config| {
            config.devices = Some(vec![DeviceMapping {
                path_on_host: Some("/dev/kvm".into()),
                path_in_container: Some("/dev/kvm".into()),
                cgroup_permissions: Some("rwm".into()),
            }]);
            config.publish_all_ports = Some(false);
            config.port_bindings = Some(
                [(
                    "2222/tcp".to_owned(),
                    Some(vec![PortBinding {
                        host_ip: Some("127.0.0.1".into()),
                        host_port: Some(String::new()),
                    }]),
                )]
                .into(),
            );
        })
        .start()
        .map_err(|e| format!("starting {vm}: {e}"))
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A path from the environment to what was built before (README.md, How they
/// run). Relative to the repository, as cargo runs the tests in tests/e2e.
pub(crate) fn prebuilt(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(|v| repository().join(v))
}

pub(crate) fn image_url(os: &str) -> Result<String, String> {
    let images = include_str!("../images.txt");
    let mut known = Vec::new();
    for line in images.lines().filter(|line| !line.starts_with('#')) {
        if let Some((name, url)) = line.split_once(' ') {
            if name == os {
                return Ok(url.to_owned());
            }
            known.push(name);
        }
    }
    Err(format!(
        "set PARITY_E2E_OS to one of {}, not '{os}'",
        known.join(", ")
    ))
}

/// Only if the server's file is newer: -z compares with the time of FILE, -R
/// sets it. An unfinished download never replaces FILE.
fn download_image(url: &str, file: &Path) -> Result<(), String> {
    let part = file.with_extension("qcow2.part");
    let _ = fs::remove_file(&part);
    let mut curl = Command::new("curl");
    curl.args(["-fsSL", "-R", "-o"]).arg(&part);
    if file.exists() {
        curl.arg("-z").arg(file);
    } else {
        eprintln!("downloading {url}");
    }
    run(curl.arg(url))?;
    // Missing or empty if FILE is up to date.
    if fs::metadata(&part).is_ok_and(|m| m.len() > 0) {
        fs::rename(&part, file).map_err(|e| e.to_string())?;
    }
    let _ = fs::remove_file(&part);
    Ok(())
}

fn message(failed: &Failed) -> String {
    failed.message().unwrap_or("failed").to_owned()
}

pub(crate) fn run(command: &mut Command) -> Result<String, String> {
    let out = command
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("{command:?}: {e}"))?;
    check(&format!("{command:?}"), &out)
}

fn check(what: &str, out: &Output) -> Result<String, String> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{what}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim_end()
        ))
    }
}
