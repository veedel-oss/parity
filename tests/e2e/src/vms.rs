//! Two VMs, `vm1` and `vm2`, each a qemu in a container (README.md, How they
//! run). The containers are removed when `Vms` is dropped, and by the
//! watchdog of testcontainers on Ctrl-C.

use std::cell::Cell;
use std::cmp::Reverse;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError, RwLock, RwLockWriteGuard};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use libtest_mimic::Failed;
use tempfile::TempDir;
use testcontainers::bollard::models::{DeviceMapping, PortBinding};
use testcontainers::core::{AccessMode, IntoContainerPort, Mount, WaitFor};
use testcontainers::runners::{SyncBuilder, SyncRunner};
use testcontainers::{Container, GenericBuildableImage, GenericImage, ImageExt};

use crate::{Access, Test};

thread_local! {
    /// Whether the test on this thread may change the VMs, set by `Vms::run_test`.
    static MAY_CHANGE: Cell<bool> = const { Cell::new(false) };
}

pub(crate) const TARGET: &str = "x86_64-unknown-linux-musl";
pub(crate) const NAMES: [&str; 2] = ["vm1", "vm2"];

pub(crate) struct Vms {
    /// The CLI, run here.
    pub(crate) bin: PathBuf,
    pub(crate) version: String,
    /// The collector, installed on the VMs, and its version there.
    collector: Collector,
    pub(crate) collect_version: String,
    pub(crate) ssh_config: PathBuf,
    /// The ssh config of the harness's own commands: those as root share one connection per VM, the one `boot` opens.
    harness_ssh: PathBuf,
    /// Whether the scenario is built. A test that only reads holds it for
    /// reading, one that runs alone for writing (README.md, How they are
    /// written).
    scenario: RwLock<bool>,
    /// Which of the kinds of tests that share the VMs runs now: those that read, or those of `Access::Together`.
    sharing: Sharing,
    /// Why the VMs are no longer as the tests expect, after a change that
    /// could not be undone or a failed scenario: every test from then on fails.
    left_changed: OnceLock<String>,
    /// How long each test that ran took, by its name: see `run_test`.
    times: Mutex<Vec<(String, Duration)>>,
    containers: Vec<Container<GenericImage>>,
    _work: TempDir,
}

/// What the VMs get as parity-collect (README.md, How they run).
enum Collector {
    /// A binary, packaged on the VMs.
    Binary(PathBuf),
    /// A package, such as a release's.
    Package(PathBuf),
}

impl Vms {
    pub(crate) fn boot(os: &str) -> Result<Self, Failed> {
        let root = repository();
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))
            .ok_or("neither XDG_CACHE_HOME nor HOME set")?
            .join("parity-vm");
        fs::create_dir_all(&cache)?;
        let image = format!("{os}.qcow2");
        Image::of(os)?.download(&cache.join(&image))?;

        let (bin, collector) = binaries(&root)?;
        let version = version_in(&run(Command::new(&bin).arg("--version"))?, "parity")?;

        let runner = match std::env::var("PARITY_E2E_IMAGE") {
            Ok(image) if !image.is_empty() => {
                let (name, tag) = image
                    .rsplit_once(':')
                    .filter(|(_, tag)| !tag.contains('/'))
                    .unwrap_or((&image, "latest"));
                GenericImage::new(name, tag)
            }
            _ => GenericBuildableImage::new("parity-vm-runner", "latest")
                .with_dockerfile(here.join("Dockerfile"))
                .build_image()
                .map_err(|e| format!("building the runner image: {e}"))?,
        };

        // qemu runs as the image's user: it gets the group of the host's /dev/kvm, for hosts where only that group may open it.
        let kvm_group = fs::metadata("/dev/kvm")
            .map_err(|e| format!("/dev/kvm: {e}"))?
            .gid();

        let work = tempfile::tempdir()?;
        let key = work.path().join("key");
        run(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key))?;
        let public_key = fs::read_to_string(key.with_extension("pub"))?;

        let mut ssh_config = String::new();
        let mut containers = Vec::new();
        for vm in NAMES {
            let container = start_vm(&runner, vm, &image, &cache, &public_key, kvm_group)?;
            let port = container.get_host_port_ipv4(2222.tcp())?;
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
        fs::write(&ssh_config_path, &ssh_config)?;
        let harness_ssh = work.path().join("harness_ssh");
        fs::write(
            &harness_ssh,
            format!(
                "{ssh_config}Match user root\n  ControlPath {}/%C\n",
                work.path().display()
            ),
        )?;

        let mut vms = Self {
            bin,
            collector,
            collect_version: String::new(),
            scenario: RwLock::new(false),
            sharing: Sharing::default(),
            left_changed: OnceLock::new(),
            times: Mutex::default(),
            version,
            ssh_config: ssh_config_path,
            harness_ssh,
            containers,
            _work: work,
        };
        for (i, vm) in NAMES.iter().enumerate() {
            vms.wait_for(vm, &vms.containers[i])?;
            vms.collect_version = vms.install_collector(vm)?;
            // Their services change files on one VM a moment before the other, such as apt-listchanges at every full hour.
            vms.root(vm, "systemctl stop '*.timer'")?;
            let kernel = vms.ssh(vm, "uname -r")?;
            eprintln!("{vm}: {os}, Linux {}", kernel.trim());
        }
        // Opened here, with no output: a master that one of the harness's commands started would keep that command's pipes open.
        for vm in NAMES {
            let started = Command::new("ssh")
                .arg("-F")
                .arg(&vms.harness_ssh)
                .args(["-M", "-N", "-f", &format!("root@{vm}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if !started.success() {
                return Err(format!("no master connection to root@{vm}").into());
            }
        }
        Ok(vms)
    }

    /// Copies FILES to DEST on VM, as the ssh config's user: a directory, or
    /// the name of one file.
    pub(crate) fn copy(&self, vm: &str, files: &[PathBuf], dest: &str) -> Result<(), Failed> {
        run(Command::new("scp")
            .args(["-q", "-F"])
            .arg(&self.harness_ssh)
            .args(files)
            .arg(format!("{vm}:{dest}")))?;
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

    fn ssh_with_input(&self, target: &str, script: &str, input: &str) -> Result<String, Failed> {
        let mut child = Command::new("ssh")
            .arg("-F")
            .arg(&self.harness_ssh)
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
        check(&format!("ssh {target} {script}"), &out)
    }

    /// Runs TEST, named NAME, with what ACCESS asks for: tests that only read run at the same time, those of `Access::Together` too, the
    /// others alone. Its time counts its own run with the undo of its changes and the process check after it, not the wait for its turn
    /// or for the scenario.
    pub(crate) fn run_test(&self, name: &str, access: Access, test: Test) -> Result<(), Failed> {
        if matches!(access, Access::Alone | Access::AloneWithoutScenario) {
            let mut built = self
                .scenario
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            self.unchanged()?;
            if access == Access::AloneWithoutScenario {
                self.set_scenario(&mut built, false)?;
            }
            MAY_CHANGE.set(true);
            let start = Instant::now();
            // Also after a failed test; processes left by it or by any before it.
            let errors: Vec<String> = [test(self), self.unchanged(), self.no_processes_left()]
                .into_iter()
                .filter_map(Result::err)
                .map(|e| message(&e))
                .collect();
            self.took(name, start);
            return if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("\n").into())
            };
        }
        let built = self.scenario.read().unwrap_or_else(PoisonError::into_inner);
        let _reading = if access == Access::ReadsScenario && !*built {
            drop(built);
            let mut built = self
                .scenario
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            self.set_scenario(&mut built, true)?;
            RwLockWriteGuard::downgrade(built)
        } else {
            built
        };
        self.unchanged()?;
        if access == Access::Together {
            let turn = self.sharing.enter(true);
            MAY_CHANGE.set(true);
            let start = Instant::now();
            let tested = test(self);
            // As after a test that runs alone, once the last of the group ended: before, the others' processes still run.
            let left = turn.end(|| {
                self.unchanged()?;
                self.no_processes_left()
            });
            self.took(name, start);
            let errors: Vec<String> = [tested, left]
                .into_iter()
                .filter_map(Result::err)
                .map(|e| message(&e))
                .collect();
            return if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("\n").into())
            };
        }
        let _turn = self.sharing.enter(false);
        MAY_CHANGE.set(false);
        let start = Instant::now();
        let tested = test(self);
        self.took(name, start);
        tested
    }

    fn took(&self, name: &str, start: Instant) {
        self.times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name.to_owned(), start.elapsed()));
    }

    /// The times of the tests that ran, the longest first.
    pub(crate) fn times(&self) -> Vec<(String, Duration)> {
        let mut times = self
            .times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        times.sort_by_key(|t| Reverse(t.1));
        times
    }

    fn unchanged(&self) -> Result<(), Failed> {
        match self.left_changed.get() {
            Some(e) => Err(e.clone().into()),
            None => Ok(()),
        }
    }

    /// Runs SETUP as root on VM now, and UNDO when the guard is dropped, also
    /// if the test fails. Only in a test that runs alone or together.
    pub(crate) fn change<'a>(
        &'a self,
        vm: &'a str,
        setup: &str,
        undo: &'a str,
    ) -> Result<Change<'a>, Failed> {
        if !MAY_CHANGE.get() {
            return Err(
                "vms.change in a test that only reads: declare it Access::Alone or Access::Together"
                    .into(),
            );
        }
        let change = Change {
            vms: self,
            vm,
            undo,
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
        both(|vm| {
            let mode = match (want, vm) {
                (false, _) => "remove",
                (true, "vm1") => "a",
                (true, _) => "b",
            };
            self.ssh_with_input(
                &format!("root@{vm}"),
                &format!("bash -s {mode}"),
                include_str!("../scenario.sh"),
            )
        })
        .map_err(|e| {
            let action = if want { "building" } else { "removing" };
            let e = format!("{action} the scenario failed: {}", message(&e));
            let _ = self.left_changed.set(e.clone());
            Failed::from(e)
        })?;
        *built = want;
        Ok(())
    }

    /// No process of parity-collect is left on either VM, after a few seconds for
    /// those that are ending.
    pub(crate) fn no_processes_left(&self) -> Result<(), Failed> {
        let left = both(|vm| {
            self.root(
                vm,
                r#"for _ in $(seq 10); do
                    left=$(ps -eo pid=,user=,args= | awk '$3 ~ /parity-collect$/')
                    [ -z "$left" ] && break
                    sleep 0.5
                done
                printf '%s' "$left""#,
            )
        })?;
        for (vm, left) in NAMES.iter().zip(left) {
            if !left.is_empty() {
                return Err(format!("processes left on {vm}:\n{left}").into());
            }
        }
        Ok(())
    }

    fn wait_for(&self, vm: &str, container: &Container<GenericImage>) -> Result<(), Failed> {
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
        )
        .into())
    }

    /// Installs the package parity-collect on VM and returns the version the
    /// installed collector reports.
    fn install_collector(&self, vm: &str) -> Result<String, Failed> {
        let deb = "/tmp/parity-deb";
        // Not -p: root installs what it holds, so it must not be one that another user of the VM made first.
        self.ssh(vm, &format!("mkdir {deb}"))?;
        let package = match &self.collector {
            Collector::Package(package) => {
                let to = format!("{deb}/parity-collect.deb");
                self.copy(vm, std::slice::from_ref(package), &to)?;
                to
            }
            Collector::Binary(bin) => self.package_collector(vm, bin, deb)?,
        };
        self.ssh(
            vm,
            &format!(
                r#"echo testerpw | sudo -S -p "" sh -c "
                    dpkg -i {package} >/dev/null &&
                    install -o root -g root -m 0600 ~tester/.ssh/authorized_keys /root/.ssh/authorized_keys" &&
                rm -r {deb}"#
            ),
        )?;
        version_in(&self.ssh(vm, "parity-collect --version")?, "parity-collect")
    }

    /// Builds the package of BIN in DEB, made by `install_collector`, on VM, with `packaging/deb/build.sh`, the files it reads and the
    /// copyright file next to BIN, since the host may have no dpkg-deb, and returns its path. The VM has no git, so a fixed time stands
    /// in for the commit's.
    fn package_collector(&self, vm: &str, bin: &Path, deb: &str) -> Result<String, Failed> {
        let root = repository();
        self.ssh(
            vm,
            &format!("mkdir -p {deb}/packaging/deb/parity-collect {deb}/crates/parity-collect"),
        )?;
        for (files, dir) in [
            (vec![bin.to_owned()], format!("{deb}/parity-collect")),
            (vec![copyright_of(bin)], format!("{deb}/copyright")),
            (
                vec![root.join("packaging/deb/build.sh")],
                format!("{deb}/packaging/deb/"),
            ),
            (
                vec![root.join("packaging/deb/parity-collect/control")],
                format!("{deb}/packaging/deb/parity-collect/"),
            ),
            (
                vec![root.join("crates/parity-collect/CHANGELOG.md")],
                format!("{deb}/crates/parity-collect/"),
            ),
        ] {
            self.copy(vm, &files, &dir)?;
        }
        let package = self.ssh(
            vm,
            &format!(
                "chmod 755 {deb}/parity-collect {deb}/packaging/deb/build.sh &&
                SOURCE_DATE_EPOCH=0 {deb}/packaging/deb/build.sh {deb}/parity-collect {deb}/copyright {deb}"
            ),
        )?;
        Ok(package.trim().to_owned())
    }
}

/// Keeps the tests that read apart from those of `Access::Together`, while those of one kind run at the same time.
#[derive(Default)]
struct Sharing {
    /// Whether those of `Access::Together` run, and how many tests.
    now: Mutex<(bool, usize)>,
    ended: Condvar,
}

impl Sharing {
    /// Waits until no test of the other kind runs.
    fn enter(&self, together: bool) -> Turn<'_> {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        while now.1 > 0 && now.0 != together {
            now = self.ended.wait(now).unwrap_or_else(PoisonError::into_inner);
        }
        *now = (together, now.1 + 1);
        Turn { sharing: self }
    }
}

/// A test's turn, given back when dropped, also after a panic.
struct Turn<'a> {
    sharing: &'a Sharing,
}

impl Turn<'_> {
    /// Gives the turn back, and runs LAST if no other test runs: no test of either kind starts meanwhile.
    fn end(self, last: impl FnOnce() -> Result<(), Failed>) -> Result<(), Failed> {
        let sharing = self.sharing;
        std::mem::forget(self);
        let mut now = sharing.now.lock().unwrap_or_else(PoisonError::into_inner);
        now.1 -= 1;
        let result = if now.1 == 0 { last() } else { Ok(()) };
        sharing.ended.notify_all();
        result
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut now = self
            .sharing
            .now
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        now.1 -= 1;
        self.sharing.ended.notify_all();
    }
}

pub(crate) struct Change<'a> {
    vms: &'a Vms,
    vm: &'a str,
    undo: &'a str,
}

impl Drop for Change<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.vms.root(self.vm, self.undo) {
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
    kvm_group: u32,
) -> Result<Container<GenericImage>, Failed> {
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
        "qemu-img create -q -f qcow2 -F qcow2 -b /cache/{image} vm.qcow2 8G
        genisoimage -quiet -output seed.iso -volid cidata -joliet -rock /seed
        exec qemu-system-x86_64 -enable-kvm -cpu host -m 1024 -smp 2 \
            -drive file=vm.qcow2,if=virtio \
            -drive file=seed.iso,if=virtio,format=raw \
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
        .with_host_config_modifier(move |config| {
            config.group_add = Some(vec![kvm_group.to_string()]);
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
        .map_err(|e| format!("starting {vm}: {e}").into())
}

pub(crate) fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The CLI and the collector: from the environment, or built (README.md, How
/// they run).
fn binaries(root: &Path) -> Result<(PathBuf, Collector), Failed> {
    let built = |name: &str| root.join("target").join(TARGET).join("release").join(name);
    let collector = match (
        prebuilt("PARITY_E2E_COLLECT_BIN"),
        prebuilt("PARITY_E2E_COLLECT_DEB"),
    ) {
        (Some(_), Some(_)) => {
            return Err("set PARITY_E2E_COLLECT_BIN or PARITY_E2E_COLLECT_DEB, not both".into());
        }
        (bin, deb) => bin.map(Collector::Binary).or(deb.map(Collector::Package)),
    };
    match (prebuilt("PARITY_E2E_BIN"), collector) {
        (Some(bin), Some(collector)) => {
            if let Collector::Binary(collect) = &collector
                && !copyright_of(collect).is_file()
            {
                return Err(format!(
                    "{} is missing: the copyright file of the collector's package, next to its binary as `make copyright` writes it",
                    copyright_of(collect).display()
                )
                .into());
            }
            Ok((bin, collector))
        }
        (None, collector @ (None | Some(Collector::Package(_)))) => {
            let packages: &[&str] = match collector {
                None => &["parity", "parity-collect"],
                Some(_) => &["parity"],
            };
            // Each on its own, as the release builds it.
            for package in packages {
                run(Command::new("cargo")
                    .args([
                        "build",
                        "--release",
                        "--locked",
                        "--target",
                        TARGET,
                        "-p",
                        package,
                    ])
                    .current_dir(root))?;
            }
            if collector.is_none() {
                // The copyright file of the collector's package, next to its binary.
                run(Command::new("make").arg("copyright").current_dir(root))?;
            }
            let collector = collector.unwrap_or_else(|| Collector::Binary(built("parity-collect")));
            Ok((built("parity"), collector))
        }
        _ => Err(
            "set PARITY_E2E_BIN together with PARITY_E2E_COLLECT_BIN or \
                  PARITY_E2E_COLLECT_DEB, PARITY_E2E_COLLECT_DEB alone, or none of them"
                .into(),
        ),
    }
}

/// The copyright file of the package of the binary BIN: `<BIN>.copyright` (docs/maintaining.md, License notices).
fn copyright_of(bin: &Path) -> PathBuf {
    let mut copyright = bin.as_os_str().to_owned();
    copyright.push(".copyright");
    PathBuf::from(copyright)
}

/// The version in OUT, as `NAME --version` prints it: `NAME <version>`.
fn version_in(out: &str, name: &str) -> Result<String, Failed> {
    out.trim()
        .strip_prefix(&format!("{name} "))
        .map(str::to_owned)
        .ok_or_else(|| format!("{name} --version printed {out:?}").into())
}

/// A path from the environment to what was built or downloaded before
/// (README.md, How they run). Relative to the repository, as cargo runs the
/// tests in tests/e2e.
pub(crate) fn prebuilt(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(|v| repository().join(v))
}

/// An OS's line in images.txt.
pub(crate) struct Image {
    url: String,
    sha512: String,
}

impl Image {
    pub(crate) fn of(os: &str) -> Result<Self, String> {
        let images = include_str!("../images.txt");
        let mut known = Vec::new();
        for line in images.lines().filter(|line| !line.starts_with('#')) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [name, url, sha512] = fields[..] else {
                return Err(format!("images.txt: not 'OS URL SHA512': {line}"));
            };
            if name == os {
                return Ok(Self {
                    url: url.to_owned(),
                    sha512: sha512.to_owned(),
                });
            }
            known.push(name);
        }
        Err(format!(
            "set PARITY_E2E_OS to one of {}, not '{os}'",
            known.join(", ")
        ))
    }

    /// FILE is kept if its SHA512 matches, downloaded again otherwise. A download that is unfinished or does not match never replaces FILE.
    fn download(&self, file: &Path) -> Result<(), Failed> {
        if file.exists() && sha512(file)? == self.sha512 {
            return Ok(());
        }
        let part = file.with_extension("qcow2.part");
        let _ = fs::remove_file(&part);
        eprintln!("downloading {}", self.url);
        let checked = self.fetch(&part).and_then(|()| {
            let sha512 = sha512(&part)?;
            if sha512 == self.sha512 {
                Ok(())
            } else {
                Err(format!("{}: SHA512 {sha512}, not as in images.txt", self.url).into())
            }
        });
        match checked {
            Ok(()) => Ok(fs::rename(&part, file)?),
            Err(e) => {
                let _ = fs::remove_file(&part);
                Err(e)
            }
        }
    }

    /// Retries also after a lost connection or a stall below 10 kB/s for 30 s, and resumes where it stopped (-C -), maybe from another
    /// mirror: the SHA512 decides.
    fn fetch(&self, part: &Path) -> Result<(), Failed> {
        run(Command::new("curl")
            .args(["-fsSL", "--connect-timeout", "10"])
            .args(["--retry", "5", "--retry-delay", "5", "--retry-all-errors"])
            .args(["--speed-limit", "10000", "--speed-time", "30"])
            .args(["-C", "-", "-o"])
            .arg(part)
            .arg(&self.url))?;
        Ok(())
    }
}

fn sha512(file: &Path) -> Result<String, Failed> {
    let out = run(Command::new("sha512sum").arg(file))?;
    Ok(out.split_whitespace().next().unwrap_or_default().to_owned())
}

pub(crate) fn message(failed: &Failed) -> String {
    failed.message().unwrap_or("failed").to_owned()
}

/// WORK on both VMs at the same time; the first error of the two.
pub(crate) fn both<T: Send>(
    work: impl Fn(&'static str) -> Result<T, Failed> + Sync,
) -> Result<Vec<T>, Failed> {
    let work = &work;
    thread::scope(|s| {
        NAMES
            .map(|vm| s.spawn(move || work(vm)))
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e))
            })
            .collect()
    })
}

pub(crate) fn run(command: &mut Command) -> Result<String, Failed> {
    let out = command
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("{command:?}: {e}"))?;
    check(&format!("{command:?}"), &out)
}

fn check(what: &str, out: &Output) -> Result<String, Failed> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{what}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim_end()
        )
        .into())
    }
}
