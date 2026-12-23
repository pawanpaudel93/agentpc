//! The helper process: one macOS VM in Apple's Virtualization framework.
//!
//! The framework is driven from the main queue, which `NSApplication` runs on the main thread;
//! everything else (the control socket, waiting for completions) is on threads that send it
//! closures (`on_main`).

use std::cell::RefCell;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use block2::{DynBlock, RcBlock};
use dispatch2::DispatchQueue;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, MainThreadMarker, define_class, msg_send};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{
    NSActivityOptions, NSArray, NSData, NSError, NSFileHandle, NSProcessInfo, NSString, NSURL,
};
use objc2_virtualization::*;

use super::{Boot, Identity, RestoreImage, instance_of, net, qmp, rfb, ws};
use crate::instance::Instance;
use crate::log;

thread_local! {
    /// The VM, which only the main thread may touch.
    static VM: RefCell<Option<Retained<VZVirtualMachine>>> = const { RefCell::new(None) };
    /// Its delegate, which it doesn't keep alive itself.
    static WATCHER: RefCell<Option<Retained<Watcher>>> = const { RefCell::new(None) };
    /// Apple's VNC server for it, kept alive.
    static VNC: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
    /// Why Apple's framework can't save this VM's memory, if it can't.
    static UNSAVABLE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The installer, during an install.
    static INSTALLER: RefCell<Option<Retained<VZMacOSInstaller>>> = const { RefCell::new(None) };
}

define_class!(
    /// Logs why the VM stopped, which the framework tells only its delegate.
    // SAFETY: NSObject has no rules for subclasses, and this one has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "AgentpcWatcher"]
    struct Watcher;

    // SAFETY: NSObject provides it all.
    unsafe impl NSObjectProtocol for Watcher {}

    // SAFETY: the method has the protocol's signature.
    unsafe impl VZVirtualMachineDelegate for Watcher {
        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop(&self, _vm: &VZVirtualMachine, error: &NSError) {
            log!("the VM stopped with an error: {}", describe(error));
        }
    }
);

/// How long the main queue may take to run something that doesn't wait.
const PROMPT: Duration = Duration::from_secs(30);

/// Run `f` on the main queue and return what it returns.
fn on_main<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    DispatchQueue::main().exec_async(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(PROMPT)
        .context("the virtual machine's main queue is stuck")
}

fn with_vm<T: Send + 'static>(
    f: impl FnOnce(&VZVirtualMachine) -> T + Send + 'static,
) -> Result<T> {
    on_main(move || VM.with_borrow(|vm| vm.as_deref().map(f)))?.context("there is no VM")
}

/// What Apple says went wrong, with the reason it often keeps apart.
fn describe(e: &NSError) -> String {
    let mut s = e.localizedDescription().to_string();
    if let Some(why) = e.localizedFailureReason() {
        let why = why.to_string();
        if !s.contains(&why) {
            s = format!("{s} {why}");
        }
    }
    let (domain, code) = (e.domain().to_string(), e.code());
    if domain == "VZErrorDomain" && code == VZErrorCode::VirtualMachineLimitExceeded.0 {
        s = format!(
            "this Mac already runs {} macOS VMs, the most Apple allows at once; stop one first \
             ({s})",
            super::MAX_RUNNING
        );
    }
    if domain == "VZErrorDomain"
        && let Some(hint) = super::start_hint(code)
    {
        s = format!("{s} {hint}");
    }
    format!("{s} ({domain} {code})")
}

type Done = DynBlock<dyn Fn(*mut NSError)>;

/// Start an operation of the framework on the main queue and wait for its completion handler.
fn complete(
    what: &str,
    limit: Duration,
    begin: impl FnOnce(&Done) -> Result<()> + Send + 'static,
) -> Result<()> {
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    on_main(move || {
        let block = RcBlock::new(move |e: *mut NSError| {
            // SAFETY: the framework passes null or a valid error.
            let _ = tx.send(match unsafe { e.as_ref() } {
                None => Ok(()),
                Some(e) => Err(describe(e)),
            });
        });
        begin(&block)
    })?
    .with_context(|| what.to_string())?;
    match rx.recv_timeout(limit) {
        Ok(done) => done.map_err(|e| anyhow!("{what}: {e}")),
        Err(_) => bail!("{what}: no answer within {} s", limit.as_secs()),
    }
}

fn complete_vm(
    what: &str,
    limit: Duration,
    begin: impl FnOnce(&VZVirtualMachine, &Done) + Send + 'static,
) -> Result<()> {
    complete(what, limit, move |done| {
        VM.with_borrow(|vm| {
            begin(vm.as_deref().context("there is no VM")?, done);
            Ok(())
        })
    })
}

fn file_url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

fn objc<T>(r: Result<T, Retained<NSError>>, what: &str) -> Result<T> {
    r.map_err(|e| anyhow!("{what}: {}", describe(&e)))
}

/// Build the VM's configuration. Runs on the main thread.
///
/// Ordinary VMs have only devices whose state can be saved, so snapshots and checkpoints work.
/// `build` adds USB input devices, which Recovery and the login window take from the start.
fn configure(
    inst: &Instance,
    network: OwnedFd,
    build: bool,
) -> Result<Retained<VZVirtualMachineConfiguration>> {
    let id = Identity::read(&inst.identity())?;
    let data = |b64: &str| -> Result<Retained<NSData>> {
        Ok(NSData::with_bytes(
            &STANDARD.decode(b64).context("bad identity file")?,
        ))
    };
    // SAFETY: plain construction and property setting of framework objects, on the main thread,
    // with arguments of the types the bindings declare.
    unsafe {
        let model = VZMacHardwareModel::initWithDataRepresentation(
            VZMacHardwareModel::alloc(),
            &*data(&id.hardware_model)?,
        )
        .context("bad hardware model in the identity file")?;
        if !model.isSupported() {
            bail!(
                "this Mac's macOS can't run {}: its virtual hardware is too new; update macOS",
                inst.image
            );
        }
        let machine = VZMacMachineIdentifier::initWithDataRepresentation(
            VZMacMachineIdentifier::alloc(),
            &*data(&id.machine_id)?,
        )
        .context("bad machine identifier in the identity file")?;
        let platform = VZMacPlatformConfiguration::new();
        platform.setHardwareModel(&model);
        platform.setMachineIdentifier(&machine);
        platform.setAuxiliaryStorage(Some(&VZMacAuxiliaryStorage::initWithURL(
            VZMacAuxiliaryStorage::alloc(),
            &file_url(&inst.vars()),
        )));

        let c = VZVirtualMachineConfiguration::new();
        c.setPlatform(&platform);
        c.setBootLoader(Some(&VZMacOSBootLoader::new()));
        let (mem, cpus) = inst.size();
        c.setMemorySize(
            (u64::from(mem) << 30)
                .min(VZVirtualMachineConfiguration::maximumAllowedMemorySize())
                .max(VZVirtualMachineConfiguration::minimumAllowedMemorySize()),
        );
        c.setCPUCount(
            (cpus as usize)
                .min(VZVirtualMachineConfiguration::maximumAllowedCPUCount())
                .max(VZVirtualMachineConfiguration::minimumAllowedCPUCount()),
        );

        let disk = objc(
            VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &file_url(&inst.disk()),
                false,
            ),
            "open the disk",
        )?;
        let disk = VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            &disk,
        );
        c.setStorageDevices(&NSArray::from_slice(&[&**disk]));

        // A low density keeps the desktop unscaled: one point is one pixel for click tools.
        let display =
            VZMacGraphicsDisplayConfiguration::initWithWidthInPixels_heightInPixels_pixelsPerInch(
                VZMacGraphicsDisplayConfiguration::alloc(),
                1280,
                800,
                80,
            );
        let graphics = VZMacGraphicsDeviceConfiguration::new();
        graphics.setDisplays(&NSArray::from_slice(&[&*display]));
        c.setGraphicsDevices(&NSArray::from_slice(&[&**graphics]));

        let handle = NSFileHandle::initWithFileDescriptor_closeOnDealloc(
            NSFileHandle::alloc(),
            network.into_raw_fd(),
            true,
        );
        let attachment = VZFileHandleNetworkDeviceAttachment::initWithFileHandle(
            VZFileHandleNetworkDeviceAttachment::alloc(),
            &handle,
        );
        let nic = VZVirtioNetworkDeviceConfiguration::new();
        nic.setAttachment(Some(&attachment));
        nic.setMACAddress(
            &*VZMACAddress::initWithString(VZMACAddress::alloc(), &NSString::from_str(net::MAC))
                .context("bad MAC address")?,
        );
        c.setNetworkDevices(&NSArray::from_slice(&[&**nic]));

        let keyboard = VZMacKeyboardConfiguration::new();
        let trackpad = VZMacTrackpadConfiguration::new();
        if build {
            let usb = VZUSBKeyboardConfiguration::new();
            let pointer = VZUSBScreenCoordinatePointingDeviceConfiguration::new();
            c.setKeyboards(&NSArray::from_slice(&[&**usb, &**keyboard]));
            c.setPointingDevices(&NSArray::from_slice(&[&**pointer, &**trackpad]));
        } else {
            c.setKeyboards(&NSArray::from_slice(&[&**keyboard]));
            c.setPointingDevices(&NSArray::from_slice(&[&**trackpad]));
        }
        objc(c.validateWithError(), "the VM's configuration")?;
        Ok(c)
    }
}

/// The login an image has, as Setup Assistant would make it (macOS 27 or newer, on a host and
/// for a guest of it). The bindings predate these classes, so they are looked up by name.
unsafe fn provision(options: &VZMacOSVirtualMachineStartOptions) -> Result<()> {
    let class = AnyClass::get(c"VZMacGuestProvisioningOptions")
        .context("this macOS can't set up a new guest by itself (macOS 27 can)")?;
    let agent = NSString::from_str("agent");
    // SAFETY: the class and selectors are Apple's documented macOS 27 API, called with the
    // documented argument types; the caller is on the main thread.
    unsafe {
        let user: Retained<AnyObject> = msg_send![class, new];
        let _: () = msg_send![&*user, setFullName: &*agent];
        let _: () = msg_send![&*user, setUsername: &*agent];
        let _: () = msg_send![&*user, setPassword: &*agent];
        let _: () = msg_send![&*user, setLogsInAutomatically: true];
        let _: () = msg_send![&*user, setEnablesRemoteLogin: true];
        let set: Result<(), Retained<NSError>> =
            msg_send![options, setGuestProvisioningOptions: &*user, error: _];
        objc(set, "set up the new guest's user")
    }
}

/// Apple's VNC server on `port` with `password`: a private class, as the framework only offers
/// a view for an app's window. Runs on the main thread.
unsafe fn start_vnc(vm: &VZVirtualMachine, port: u16, password: &str) -> Result<()> {
    let (Some(security), Some(server)) = (
        AnyClass::get(c"_VZVNCAuthenticationSecurityConfiguration"),
        AnyClass::get(c"_VZVNCServer"),
    ) else {
        bail!("this macOS has no VNC server for virtual machines");
    };
    // SAFETY: selectors and argument types as every known user of these classes passes them.
    unsafe {
        let new: Allocated<AnyObject> = msg_send![security, alloc];
        let security: Retained<AnyObject> =
            msg_send![new, initWithPassword: &*NSString::from_str(password)];
        let new: Allocated<AnyObject> = msg_send![server, alloc];
        let server: Retained<AnyObject> = msg_send![
            new,
            initWithPort: port,
            queue: DispatchQueue::main(),
            securityConfiguration: &*security
        ];
        let _: () = msg_send![&*server, setVirtualMachine: vm];
        let _: () = msg_send![&*server, start];
        VNC.set(Some(server));
    }
    Ok(())
}

/// The port the VNC server listens on: 0 until it does, and for good if it couldn't have it.
fn vnc_server_port() -> Result<u16> {
    on_main(|| {
        // SAFETY: the property every known user of the class reads, a 16-bit number.
        VNC.with_borrow(|server| {
            server
                .as_deref()
                .map_or(0, |s| unsafe { msg_send![s, port] })
        })
    })
}

/// The VM as the control socket sees it.
struct Machine {
    inst: Instance,
    network: Mutex<Option<net::Network>>,
    monitor: PathBuf,
    password: String,
}

impl Machine {
    /// Bring the network back if it died, with its UDP forwards. (TCP ones are SSH tunnels,
    /// which end with their connection.)
    fn keep_network(&self) -> Result<()> {
        let mut network = self.network.lock().unwrap_or_else(|e| e.into_inner());
        let Some(network) = network.as_mut() else {
            return Ok(());
        };
        if network.revive(Duration::from_secs(10))? {
            crate::ops::add_udp_forwards_again(&self.inst, |line| {
                net::monitor_command(&self.monitor, line)
            });
        }
        Ok(())
    }

    /// End the helper: with the VM gone, or to make it so.
    fn exit(&self, code: i32) -> ! {
        drop(self.network.lock().map(|mut n| n.take()));
        let _ = std::fs::remove_file(self.inst.qmp_socket());
        let _ = std::fs::remove_file(self.inst.pid_file());
        std::process::exit(code)
    }
}

fn state() -> Result<VZVirtualMachineState> {
    // SAFETY: a property read, on the main queue.
    with_vm(|vm| unsafe { vm.state() })
}

impl qmp::Machine for Machine {
    fn status(&self) -> String {
        match state() {
            Ok(VZVirtualMachineState::Running) => "running",
            Ok(VZVirtualMachineState::Paused) => "paused",
            Ok(VZVirtualMachineState::Saving) => "save-vm",
            Ok(VZVirtualMachineState::Restoring) => "restore-vm",
            Ok(VZVirtualMachineState::Error) => "internal-error",
            Ok(VZVirtualMachineState::Stopped) => "shutdown",
            Ok(_) => "prelaunch",
            Err(_) => "unknown",
        }
        .to_string()
    }

    fn pause(&self) -> Result<()> {
        if state()? == VZVirtualMachineState::Paused {
            return Ok(());
        }
        // SAFETY (here and below): called on the main queue with a completion block.
        complete_vm("pause the VM", PROMPT, |vm, done| unsafe {
            vm.pauseWithCompletionHandler(done)
        })
    }

    fn resume(&self) -> Result<()> {
        if state()? == VZVirtualMachineState::Running {
            return Ok(());
        }
        complete_vm("resume the VM", PROMPT, |vm, done| unsafe {
            vm.resumeWithCompletionHandler(done)
        })
    }

    fn save(&self, to: &Path) -> Result<()> {
        if let Some(why) = on_main(|| UNSAVABLE.with_borrow(Clone::clone))? {
            bail!("{} ({why})", super::CANT_SAVE);
        }
        let _ = std::fs::remove_file(to);
        let to = to.to_path_buf();
        complete_vm(
            "save the VM's memory",
            Duration::from_secs(600),
            move |vm, done| unsafe {
                vm.saveMachineStateToURL_completionHandler(&file_url(&to), done)
            },
        )
    }

    /// Over SSH: the framework's own request is a press of the power button, which macOS
    /// answers with a dialog.
    fn powerdown(&self) -> Result<()> {
        let inst = self.inst.clone();
        std::thread::spawn(move || {
            let done = crate::ops::ssh(&inst, "sudo -n shutdown -h now");
            if !done.is_ok_and(|o| o.status.success()) {
                log!("{}: no shutdown over SSH; asking the VM", inst.name);
                let _ = with_vm(|vm| unsafe {
                    if vm.canRequestStop() {
                        let _ = vm.requestStopWithError();
                    }
                });
            }
        });
        Ok(())
    }

    fn quit(&self) {
        let _ = complete_vm("stop the VM", Duration::from_secs(4), |vm, done| unsafe {
            if vm.canStop() {
                vm.stopWithCompletionHandler(done);
            } else {
                done.call((std::ptr::null_mut(),));
            }
        });
        self.exit(0);
    }

    fn screenshot(&self) -> Result<Vec<u8>> {
        rfb::Client::connect(self.inst.vnc_port(), &self.password)?.screenshot()
    }

    fn monitor(&self, line: &str) -> Result<String> {
        net::monitor_command(&self.monitor, line)
    }
}

/// Set up a VM on the main thread, its network included.
fn make_vm(inst: &Instance, build: bool) -> Result<net::Network> {
    // SAFETY: a class property without preconditions.
    if !unsafe { VZVirtualMachine::isSupported() } {
        bail!("this Mac can't run virtual machines (is it one itself?)");
    }
    // stderr is the VM's log.
    let log = std::io::stderr();
    let log = std::os::fd::AsFd::as_fd(&log).try_clone_to_owned()?.into();
    let monitor = inst.qmp_socket().with_extension("net");
    let (network, fd) = net::Network::start(net::Config {
        ssh_port: inst.ssh_port(),
        offline: inst.offline(),
        monitor: &monitor,
        log,
    })?;
    let config = configure(inst, fd, build)?;
    // SAFETY: a check of a valid configuration, on the main thread. (macOS 14, which any macOS
    // guest needs.)
    UNSAVABLE.set(
        unsafe { config.validateSaveRestoreSupportWithError() }
            .map_or_else(|e| Some(describe(&e)), |()| None),
    );
    // SAFETY: the configuration was validated; the VM belongs to the main queue, which this
    // thread runs.
    let vm = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config) };
    // SAFETY: a new object of a class without state; then set on the thread the VM belongs to.
    unsafe {
        let watcher: Retained<Watcher> = msg_send![Watcher::alloc(), init];
        vm.setDelegate(Some(ProtocolObject::from_ref(&*watcher)));
        WATCHER.set(Some(watcher));
    }
    VM.set(Some(vm));
    Ok(network)
}

/// Run the main queue forever; `work` runs beside it and its failure ends the process.
fn run_loop(work: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
    let main = MainThreadMarker::new().context("not on the main thread")?;
    let app = NSApplication::sharedApplication(main);
    // No Dock icon, no menu bar.
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    // Nor App Nap, which would slow the guest down.
    let _activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        &NSString::from_str("running a virtual machine"),
    );
    std::thread::spawn(move || {
        if let Err(e) = work() {
            log!("FAIL: {e:#}");
            std::process::exit(1);
        }
    });
    app.run();
    Ok(())
}

/// `__vz-run`: run `dir`'s VM until it shuts down or is told to quit.
pub fn run_main(dir: &Path, state_file: Option<&Path>, boot: Boot) -> Result<()> {
    let inst = instance_of(dir)?;
    std::fs::write(inst.pid_file(), std::process::id().to_string())?;
    let made = make_vm(&inst, boot != Boot::Normal);
    let network = made.inspect_err(|_| {
        let _ = std::fs::remove_file(inst.pid_file());
    })?;
    let machine = Arc::new(Machine {
        password: inst.ensure_vnc_password()?,
        monitor: network.monitor().to_path_buf(),
        network: Mutex::new(Some(network)),
        inst,
    });
    let state_file = state_file.map(Path::to_path_buf);
    run_loop(move || {
        if let Err(e) = bring_up(&machine, state_file.as_deref(), boot) {
            log!("FAIL: {e:#}");
            machine.exit(1);
        }
        // The VM ends when the guest shuts down. (A guest's restart keeps it running.)
        loop {
            std::thread::sleep(Duration::from_millis(300));
            match state() {
                Ok(VZVirtualMachineState::Stopped) => {
                    log!("the VM shut down");
                    machine.exit(0);
                }
                Ok(VZVirtualMachineState::Error) => {
                    // The watcher logs why, if it hasn't yet.
                    std::thread::sleep(Duration::from_secs(1));
                    log!("the VM stopped with an error");
                    machine.exit(1);
                }
                _ => {}
            }
            // Without its network nothing reaches the VM any more, so it can't just run on.
            if let Err(e) = machine.keep_network() {
                log!("FAIL: {e:#}; ending the VM");
                machine.exit(1);
            }
        }
    })
}

/// Start (or restore) the VM, then its display, and last the control socket, whose
/// appearance tells the launcher that the VM is up.
fn bring_up(machine: &Arc<Machine>, state_file: Option<&Path>, boot: Boot) -> Result<()> {
    let inst = &machine.inst;
    // Early, before the VM runs; and again just before the server starts.
    crate::instance::require_port_free(inst.vnc_port())?;
    match state_file {
        Some(file) => {
            let file = file.to_path_buf();
            complete_vm(
                "restore the VM's memory",
                Duration::from_secs(120),
                move |vm, done| unsafe {
                    vm.restoreMachineStateFromURL_completionHandler(&file_url(&file), done)
                },
            )?;
        }
        None => start_vm(boot)?,
    }
    let (vnc_port, password) = (inst.vnc_port(), machine.password.clone());
    crate::instance::require_port_free(vnc_port)?;
    with_vm(move |vm| unsafe { start_vnc(vm, vnc_port, &password) })??;
    let deadline = Instant::now() + Duration::from_secs(10);
    let connection = loop {
        // Only once Apple's server says it has the port: whoever else answered there would be
        // taken for the VM, and given a proof of its password.
        if vnc_server_port()? == vnc_port
            && let Ok(c) = std::net::TcpStream::connect(("127.0.0.1", vnc_port))
        {
            break c;
        }
        if Instant::now() > deadline {
            bail!("the VM's VNC server did not open port {vnc_port}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    rfb::hold(connection, vnc_port, machine.password.clone());
    let browser = std::net::TcpListener::bind(("127.0.0.1", inst.ws_port()))
        .with_context(|| format!("open port {} for the browser viewer", inst.ws_port()))?;
    ws::serve(browser, vnc_port)?;

    let socket = inst.qmp_socket();
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).context("open the control socket")?;
    qmp::serve(listener, machine.clone(), state_file.is_some());
    Ok(())
}

fn start_vm(boot: Boot) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let started = complete("start the VM", Duration::from_secs(60), move |done| {
            VM.with_borrow(|vm| {
                let vm = vm.as_deref().context("there is no VM")?;
                // SAFETY: on the main queue, with options of the type macOS guests take.
                unsafe {
                    if boot == Boot::Normal {
                        vm.startWithCompletionHandler(done);
                    } else {
                        let options = VZMacOSVirtualMachineStartOptions::new();
                        match boot {
                            Boot::Provision => provision(&options)?,
                            _ => options.setStartUpFromMacOSRecovery(true),
                        }
                        vm.startWithOptions_completionHandler(&options, done);
                    }
                }
                Ok(())
            })
        });
        match started {
            // The last helper of this VM can hold the auxiliary storage a moment longer.
            Err(e)
                if format!("{e:#}").contains("auxiliary storage") && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_secs(2));
            }
            done => return done,
        }
    }
}

type RestoreDone = DynBlock<dyn Fn(*mut VZMacOSRestoreImage, *mut NSError)>;

/// Load a restore image and return what `read` takes from it.
fn load_restore_image<T: Send + 'static>(
    ipsw: Option<&Path>,
    read: impl Fn(&VZMacOSRestoreImage) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    let ipsw = ipsw.map(Path::to_path_buf);
    on_main(move || {
        let block = RcBlock::new(move |image: *mut VZMacOSRestoreImage, e: *mut NSError| {
            // SAFETY: the framework passes one of the two, valid for the call.
            let _ = tx.send(match unsafe { (image.as_ref(), e.as_ref()) } {
                (Some(image), _) => read(image),
                (None, Some(e)) => Err(anyhow!("{}", describe(e))),
                (None, None) => Err(anyhow!("no restore image and no reason why")),
            });
        });
        let block: &RestoreDone = &block;
        // SAFETY: a completion block of the declared type.
        unsafe {
            match ipsw {
                Some(p) => VZMacOSRestoreImage::loadFileURL_completionHandler(&file_url(&p), block),
                None => VZMacOSRestoreImage::fetchLatestSupportedWithCompletionHandler(block),
            }
        }
    })?;
    rx.recv_timeout(Duration::from_secs(120))
        .context("no answer about the macOS restore image within 120 s")?
        .context("read the macOS restore image")
}

/// `__vz-restore-image`: print a `RestoreImage` as JSON.
pub fn restore_image_main(ipsw: Option<&Path>) -> Result<()> {
    let ipsw = ipsw.map(Path::to_path_buf);
    run_loop(move || {
        // SAFETY: property reads.
        let image = load_restore_image(ipsw.as_deref(), |image| unsafe {
            let v = image.operatingSystemVersion();
            let mut version = format!("{}.{}", v.majorVersion, v.minorVersion);
            if v.patchVersion > 0 {
                version += &format!(".{}", v.patchVersion);
            }
            Ok(RestoreImage {
                url: image
                    .URL()
                    .absoluteString()
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                version,
                build: image.buildVersion().to_string(),
                supported: image.isSupported()
                    && image.mostFeaturefulSupportedConfiguration().is_some(),
            })
        })?;
        println!("{}", serde_json::to_string(&image)?);
        std::process::exit(0)
    })
}

/// `__vz-install`: install macOS from `ipsw` onto a new disk in `dir`.
pub fn install_main(dir: &Path, ipsw: &Path, disk_gb: u64) -> Result<()> {
    let inst = instance_of(dir)?;
    let ipsw = std::path::absolute(ipsw)?;
    std::fs::write(inst.pid_file(), std::process::id().to_string())?;
    run_loop(move || {
        let done = install(&inst, &ipsw, disk_gb);
        let _ = std::fs::remove_file(inst.pid_file());
        done?;
        std::process::exit(0)
    })
}

fn install(inst: &Instance, ipsw: &Path, disk_gb: u64) -> Result<()> {
    let (model, min_mem, min_cpus) = load_restore_image(Some(ipsw), |image| {
        // SAFETY: property reads.
        unsafe {
            let needs = image
                .mostFeaturefulSupportedConfiguration()
                .context("this Mac can't run that macOS in a VM; update macOS")?;
            Ok((
                needs.hardwareModel().dataRepresentation().to_vec(),
                needs.minimumSupportedMemorySize(),
                needs.minimumSupportedCPUCount(),
            ))
        }
    })?;
    let (mem, cpus) = inst.size();
    if u64::from(mem) << 30 < min_mem || (cpus as usize) < min_cpus {
        bail!(
            "that macOS needs {} GB and {min_cpus} CPUs",
            min_mem.div_ceil(1 << 30)
        );
    }
    std::fs::File::create(inst.disk())?.set_len(disk_gb * 1_000_000_000)?;
    let (setup, file) = (inst.clone(), ipsw.to_path_buf());
    let network = on_main(move || -> Result<net::Network> {
        // SAFETY: construction on the main thread with valid arguments.
        unsafe {
            let hardware = VZMacHardwareModel::initWithDataRepresentation(
                VZMacHardwareModel::alloc(),
                &NSData::with_bytes(&model),
            )
            .context("the restore image names an unknown hardware model")?;
            objc(
                VZMacAuxiliaryStorage::initCreatingStorageAtURL_hardwareModel_options_error(
                    VZMacAuxiliaryStorage::alloc(),
                    &file_url(&setup.vars()),
                    &hardware,
                    VZMacAuxiliaryStorageInitializationOptions::AllowOverwrite,
                ),
                "make the auxiliary storage",
            )?;
            Identity {
                hardware_model: STANDARD.encode(&model),
                machine_id: STANDARD
                    .encode(VZMacMachineIdentifier::new().dataRepresentation().to_vec()),
            }
            .write(&setup.identity())?;
            let network = make_vm(&setup, true)?;
            VM.with_borrow(|vm| {
                let vm = vm.as_deref().context("there is no VM")?;
                INSTALLER.set(Some(
                    VZMacOSInstaller::initWithVirtualMachine_restoreImageURL(
                        VZMacOSInstaller::alloc(),
                        vm,
                        &file_url(&file),
                    ),
                ));
                Ok(network)
            })
        }
    })??;

    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = finished.clone();
    std::thread::spawn(move || {
        let mut said = 0;
        while !watch.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(2));
            // SAFETY: a property read on the main queue.
            let at = on_main(|| {
                INSTALLER.with_borrow(|i| {
                    i.as_deref()
                        .map(|i| unsafe { i.progress() }.fractionCompleted())
                })
            });
            if let Ok(Some(at)) = at {
                let percent = (at * 100.0) as u32;
                if percent >= said + 10 {
                    said = percent / 10 * 10;
                    log!("installing macOS: {said}%");
                }
            }
        }
    });
    let done = complete("install macOS", Duration::from_secs(3600), |done| {
        INSTALLER.with_borrow(|i| {
            let installer = i.as_deref().context("there is no installer")?;
            // SAFETY: on the main queue, once.
            unsafe { installer.installWithCompletionHandler(done) };
            Ok(())
        })
    });
    finished.store(true, std::sync::atomic::Ordering::SeqCst);
    done?;
    // The new system settles its first boot's firmware state just after the installer is done.
    std::thread::sleep(Duration::from_secs(30));
    let _ = complete_vm("stop the VM", Duration::from_secs(30), |vm, done| unsafe {
        if vm.canStop() {
            vm.stopWithCompletionHandler(done);
        } else {
            done.call((std::ptr::null_mut(),));
        }
    });
    drop(network);
    Ok(())
}
