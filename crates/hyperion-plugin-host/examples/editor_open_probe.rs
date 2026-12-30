//! Times a VST3 plug-in's editor opens, in process or sandboxed, and dumps the process while an
//! open is slow (developer tool).
//!
//! `editor_open_probe <plugin.vst3> <inproc|sandbox> [--opens N] [--hidden] [--size WxH]
//! [--dumps DIR] [--dump-at S,S,..] [--hold S] [--name CLASS]` creates one instance (timed, with its parameter
//! list, parameter texts and state), runs its audio on a paced thread, then opens its editor
//! `N` times as a child of a container window of this process, pumping messages and idling in
//! between. `--hidden` keeps the top-level window hidden until the editor is attached (otherwise
//! it is shown and sized first); `--size` is the container's size at attach. With `--dumps`, a
//! helper process (this binary, `--dump-pid`) writes a minidump of this process and of its child
//! processes (the sandbox worker) at each `--dump-at` second of an open that is still running;
//! `cdb -z <file> -c "~*k; q"` shows the stacks. Runs third-party code; never part of the test
//! suite.
//! The binary is its own sandbox worker.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    reason = "developer tool: prints results, fails loudly, small window sizes"
)]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    probe::main()
}

#[cfg(not(windows))]
fn main() {
    println!("editor_open_probe: Windows only");
}

#[cfg(windows)]
mod probe {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use hyperion_core::{
        AudioBuffer, EventBuffer, PrepareInfo, ProcessContext, ProcessMode, Processor,
        TransportInfo,
    };
    use hyperion_plugin_host::sandbox::{
        SANDBOX_FLAG, SandboxConfig, SandboxedFormat, run_sandbox,
    };
    use hyperion_plugin_host::{
        InstantiateConfig, ParentWindow, PluginController, PluginEditor, PluginFormat,
        PluginFormatKind, Vst3Format,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE,
        PeekMessageW, RegisterClassExW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOZORDER, SetWindowPos, ShowWindow, TranslateMessage, WNDCLASSEXW, WS_CHILD,
        WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    const RATE: f64 = 48_000.0;
    const FRAMES: u32 = 256;
    const DUMP_FLAG: &str = "--dump-pid";
    /// `MINIDUMP_TYPE`: thread information and unloaded modules on top of the normal dump.
    const DUMP_TYPE: i32 = 0x1000 | 0x20;
    const TH32CS_SNAPPROCESS: u32 = 2;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[link(name = "dbghelp")]
    unsafe extern "system" {
        fn MiniDumpWriteDump(
            process: HANDLE,
            process_id: u32,
            file: HANDLE,
            dump_type: i32,
            exception: *const core::ffi::c_void,
            user_stream: *const core::ffi::c_void,
            callback: *const core::ffi::c_void,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleInitialize(reserved: *mut core::ffi::c_void) -> i32;
    }

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        process_id: u32,
        default_heap_id: usize,
        module_id: u32,
        threads: u32,
        parent_process_id: u32,
        priority: i32,
        flags: u32,
        exe_file: [u16; 260],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> HANDLE;
        fn Process32FirstW(snapshot: HANDLE, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: HANDLE, entry: *mut ProcessEntry) -> i32;
    }

    fn ms(d: Duration) -> String {
        format!("{:.0} ms", d.as_secs_f64() * 1000.0)
    }

    /// UTF-16, NUL-terminated.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// `pid` and the processes it started.
    fn with_children(pid: u32) -> Vec<u32> {
        let mut out = vec![pid];
        // SAFETY: plain snapshot call; the handle is closed below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return out;
        }
        // SAFETY: all-zero is a valid entry; `size` set as the API requires.
        let mut entry: ProcessEntry = unsafe { core::mem::zeroed() };
        entry.size = size_of::<ProcessEntry>() as u32;
        // SAFETY: valid snapshot and entry.
        let mut more = unsafe { Process32FirstW(snapshot, &raw mut entry) } != 0;
        while more {
            if entry.parent_process_id == pid && entry.process_id != pid {
                out.push(entry.process_id);
            }
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot, &raw mut entry) } != 0;
        }
        // SAFETY: our snapshot handle.
        unsafe { CloseHandle(snapshot) };
        out
    }

    /// Helper mode: dumps `pid` and its children (but not this helper) into `stem-<pid>.dmp`.
    fn dump_main(pid: u32, stem: &Path) -> ExitCode {
        // SAFETY: plain call.
        let me = unsafe { GetCurrentProcessId() };
        for target in with_children(pid).into_iter().filter(|p| *p != me) {
            // SAFETY: plain call; the handle is closed below.
            let process =
                unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, target) };
            if process.is_null() {
                continue;
            }
            let path = PathBuf::from(format!("{}-{target}.dmp", stem.display()));
            if let Ok(file) = std::fs::File::create(&path) {
                // SAFETY: valid process and file handles; no exception or callbacks.
                unsafe {
                    MiniDumpWriteDump(
                        process,
                        target,
                        file.as_raw_handle(),
                        DUMP_TYPE,
                        core::ptr::null(),
                        core::ptr::null(),
                        core::ptr::null(),
                    );
                }
            }
            // SAFETY: our process handle.
            unsafe { CloseHandle(process) };
        }
        ExitCode::SUCCESS
    }

    /// A window of this process (the application's side), destroyed on drop.
    struct Window(HWND);

    impl Window {
        fn class() -> Vec<u16> {
            let class = wide("HyperionEditorOpenProbe");
            // SAFETY: the module handle of this executable.
            let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
            let desc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                // SAFETY: an all-zero `WNDCLASSEXW` is a valid "no extra" value for the rest.
                ..unsafe { core::mem::zeroed() }
            };
            // SAFETY: valid class description; registering twice fails harmlessly.
            unsafe { RegisterClassExW(&raw const desc) };
            class
        }

        /// A hidden top-level window, or a visible child container of `parent` sized `w` x `h`.
        fn new(parent: Option<&Window>, w: i32, h: i32) -> Self {
            let class = Self::class();
            let (style, parent) = match parent {
                None => (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, core::ptr::null_mut()),
                Some(p) => (WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN, p.0),
            };
            // SAFETY: a window of the registered class on this thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    wide("HyperION editor open probe").as_ptr(),
                    style,
                    if parent.is_null() { 40 } else { 0 },
                    if parent.is_null() { 40 } else { 0 },
                    w,
                    h,
                    parent,
                    core::ptr::null_mut(),
                    GetModuleHandleW(core::ptr::null()),
                    core::ptr::null(),
                )
            };
            assert!(!hwnd.is_null(), "window");
            Self(hwnd)
        }

        fn show(&self) {
            // SAFETY: our window; shown without taking focus.
            unsafe { ShowWindow(self.0, SW_SHOWNOACTIVATE) };
        }

        fn resize(&self, w: i32, h: i32) {
            // SAFETY: our window.
            unsafe {
                SetWindowPos(
                    self.0,
                    core::ptr::null_mut(),
                    0,
                    0,
                    w,
                    h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: our window, on its thread.
            unsafe { DestroyWindow(self.0) };
        }
    }

    /// Dispatches this thread's queued window messages; returns how long that took.
    fn pump() -> Duration {
        let began = Instant::now();
        // SAFETY: an all-zero `MSG` is valid output storage.
        let mut msg: MSG = unsafe { core::mem::zeroed() };
        // SAFETY: a plain message loop on this thread's queue.
        while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            // SAFETY: a message just taken from the queue.
            unsafe {
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
        began.elapsed()
    }

    /// Pumps messages and idles for `time`; returns the longest single pump + idle step.
    fn hold(controller: &mut dyn PluginController, time: Duration) -> Duration {
        let end = Instant::now() + time;
        let mut worst = Duration::ZERO;
        while Instant::now() < end {
            let began = Instant::now();
            pump();
            controller.idle();
            worst = worst.max(began.elapsed());
            std::thread::sleep(Duration::from_millis(15));
        }
        worst
    }

    /// Paced blocks on their own thread until `stop`; returns the processor.
    fn run_audio(
        mut processor: Box<dyn Processor>,
        channels: usize,
        stop: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<Box<dyn Processor>> {
        std::thread::Builder::new()
            .name("probe audio".to_owned())
            .spawn(move || {
                let mut main = AudioBuffer::new(channels, FRAMES as usize);
                let mut events_out = EventBuffer::with_capacity(256);
                let transport = TransportInfo {
                    sample_rate: RATE,
                    ..TransportInfo::default()
                };
                let period = Duration::from_secs_f64(f64::from(FRAMES) / RATE);
                let mut next = Instant::now() + period;
                while !stop.load(Ordering::Acquire) {
                    for c in 0..main.num_channels() {
                        main.channel_mut(c).fill(0.0);
                    }
                    events_out.clear();
                    let mut ctx = ProcessContext {
                        frames: FRAMES,
                        main: main.view_mut(),
                        aux_inputs: &[],
                        aux_outputs: &mut [],
                        events_in: &[],
                        events_out: &mut events_out,
                        sysex_in: &[],
                        transport: &transport,
                    };
                    processor.process(&mut ctx);
                    let now = Instant::now();
                    if next > now {
                        std::thread::sleep(next - now);
                    }
                    next += period;
                }
                processor
            })
            .expect("audio thread")
    }

    /// Writes dumps at the given offsets of every open still running (`OPEN_STARTED` != 0).
    fn start_dumper(
        dir: PathBuf,
        at: Vec<f64>,
        open_started: Arc<AtomicU64>,
        epoch: Instant,
        quit: Arc<AtomicBool>,
    ) {
        std::thread::Builder::new()
            .name("probe dumper".to_owned())
            .spawn(move || {
                // SAFETY: plain call.
                let pid = unsafe { GetCurrentProcessId() };
                let exe = std::env::current_exe().unwrap();
                let mut done_for = 0u64;
                let mut next = 0usize;
                while !quit.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(50));
                    let started = open_started.load(Ordering::Acquire);
                    if started == 0 {
                        next = 0;
                        continue;
                    }
                    if started != done_for {
                        done_for = started;
                        next = 0;
                    }
                    let Some(offset) = at.get(next) else {
                        continue;
                    };
                    let since = epoch.elapsed().as_secs_f64() - started as f64 / 1000.0;
                    if since < *offset {
                        continue;
                    }
                    next += 1;
                    let stem = dir.join(format!("open{started}-{offset}s"));
                    let began = Instant::now();
                    let status = std::process::Command::new(&exe)
                        .arg(DUMP_FLAG)
                        .arg(pid.to_string())
                        .arg(&stem)
                        .creation_flags(CREATE_NO_WINDOW)
                        .status();
                    println!(
                        "  dump at {offset} s: {} ({}, {status:?})",
                        stem.display(),
                        ms(began.elapsed())
                    );
                }
            })
            .expect("dumper thread");
    }

    struct Options {
        path: PathBuf,
        sandbox: bool,
        opens: usize,
        hidden: bool,
        size: (i32, i32),
        dumps: Option<PathBuf>,
        dump_at: Vec<f64>,
        hold: Duration,
        audio: bool,
        /// Class to open in a multi-class module (a shell such as Waves'); the first otherwise.
        name: Option<String>,
    }

    fn options() -> Option<Options> {
        let mut args = std::env::args().skip(1);
        let path = PathBuf::from(args.next()?);
        let sandbox = match args.next()?.as_str() {
            "inproc" => false,
            "sandbox" => true,
            _ => return None,
        };
        let mut o = Options {
            path,
            sandbox,
            opens: 2,
            hidden: false,
            size: (900, 700),
            dumps: None,
            dump_at: vec![2.0, 5.0, 10.0, 15.0, 20.0],
            hold: Duration::from_secs(3),
            audio: true,
            name: None,
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--opens" => o.opens = args.next()?.parse().ok()?,
                "--hidden" => o.hidden = true,
                "--no-audio" => o.audio = false,
                "--no-ole" => {}
                "--name" => o.name = Some(args.next()?),
                "--size" => {
                    let v = args.next()?;
                    let (w, h) = v.split_once('x')?;
                    o.size = (w.parse().ok()?, h.parse().ok()?);
                }
                "--dumps" => o.dumps = Some(PathBuf::from(args.next()?)),
                "--dump-at" => {
                    o.dump_at = args
                        .next()?
                        .split(',')
                        .map(|s| s.parse().ok())
                        .collect::<Option<_>>()?;
                }
                "--hold" => o.hold = Duration::from_secs_f64(args.next()?.parse().ok()?),
                _ => return None,
            }
        }
        Some(o)
    }

    /// Descriptor of the audio class `name` of the module at `path`, without a full scan. The
    /// layout is left empty: the instance reports its own.
    fn class_descriptor(path: &Path, name: &str) -> hyperion_plugin_host::PluginDescriptor {
        let (_, classes) = Vst3Format::new().classes(path).unwrap();
        let class = classes
            .iter()
            .find(|c| c.is_audio_module() && c.name.trim() == name)
            .expect("no audio class of that name");
        hyperion_plugin_host::PluginDescriptor {
            format: PluginFormatKind::Vst3,
            id: class
                .cid
                .iter()
                .map(|b| format!("{:02X}", *b as u8))
                .collect(),
            name: class.name.clone(),
            vendor: class.vendor.clone(),
            version: class.version.clone(),
            category: hyperion_plugin_host::PluginCategory::Other,
            sub_categories: Vec::new(),
            path: path.to_path_buf(),
            layout: hyperion_core::BusLayout::default(),
            has_editor: true,
            sdk_version: String::new(),
        }
    }

    pub fn main() -> ExitCode {
        let raw: Vec<String> = std::env::args().skip(1).collect();
        if raw.iter().any(|a| a == SANDBOX_FLAG) {
            return ExitCode::from(u8::try_from(run_sandbox()).unwrap_or(1));
        }
        if raw.first().is_some_and(|a| a == DUMP_FLAG) && raw.len() == 3 {
            return dump_main(raw[1].parse().unwrap(), Path::new(&raw[2]));
        }
        let Some(o) = options() else {
            println!(
                "usage: editor_open_probe <plugin.vst3> <inproc|sandbox> [--opens N] [--hidden] \
                 [--size WxH] [--dumps DIR] [--dump-at S,S,..] [--hold S] [--no-audio] [--no-ole] \n                 [--name CLASS]"
            );
            return ExitCode::from(2);
        };
        if !raw.iter().any(|a| a == "--no-ole") {
            // SAFETY: first COM call of this thread, as the application's UI thread does
            // (drag and drop); the reserved argument must be null.
            let hr = unsafe { OleInitialize(core::ptr::null_mut()) };
            println!("OleInitialize 0x{hr:08x}");
        }
        let epoch = Instant::now();
        let began = Instant::now();
        let descriptor = match &o.name {
            // A shell module (Waves) holds hundreds of classes; scanning them all takes minutes,
            // so a named class is looked up and described without creating the others.
            Some(name) => class_descriptor(&o.path, name),
            None => Vst3Format::new()
                .scan(&o.path)
                .unwrap()
                .into_iter()
                .next()
                .expect("no plug-in in the module"),
        };
        println!(
            "{} ({}), {}, {} opens, parent {} {}x{} at attach",
            descriptor.name,
            o.path.display(),
            if o.sandbox { "sandboxed" } else { "in process" },
            o.opens,
            if o.hidden { "hidden" } else { "shown" },
            o.size.0,
            o.size.1
        );
        println!("scan {}", ms(began.elapsed()));
        let config = InstantiateConfig {
            sample_rate: RATE,
            max_block_frames: FRAMES,
            layout: None,
            all_output_buses: false,
        };
        let began = Instant::now();
        let instance = if o.sandbox {
            let mut sandbox = SandboxConfig::new(std::env::current_exe().unwrap());
            // Long enough to time a slow open instead of killing it.
            sandbox.call_timeout = Duration::from_secs(120);
            SandboxedFormat::new(PluginFormatKind::Vst3, sandbox)
                .instantiate(&descriptor, &config)
                .unwrap()
        } else if o.name.is_some() {
            Vst3Format::new()
                .instantiate_class(&descriptor.path, &descriptor.id, &config)
                .unwrap()
        } else {
            Vst3Format::new().instantiate(&descriptor, &config).unwrap()
        };
        println!("create {}", ms(began.elapsed()));
        let mut controller = instance.controller;
        let mut processor = instance.processor;
        let layout = controller.descriptor().layout.clone();
        let channels = layout.main_channels().max(1);
        let began = Instant::now();
        processor
            .prepare(&PrepareInfo {
                sample_rate: RATE,
                max_block_frames: FRAMES,
                mode: ProcessMode::Realtime,
                layout,
            })
            .unwrap();
        println!("prepare {}", ms(began.elapsed()));
        let began = Instant::now();
        let params: Vec<_> = controller.params().iter().map(|p| p.id).collect();
        let mut text_len = 0usize;
        for id in &params {
            text_len += controller
                .format_param(*id, controller.param_value(*id))
                .len();
        }
        println!(
            "{} parameters, values + texts {} ({text_len} chars)",
            params.len(),
            ms(began.elapsed())
        );
        let began = Instant::now();
        let state = controller.save_state();
        println!(
            "save state {} ({} bytes)",
            ms(began.elapsed()),
            state.map_or(0, |s| s.data.len())
        );
        let began = Instant::now();
        let programs = controller.programs().len();
        println!("programs {programs} in {}", ms(began.elapsed()));

        let stop = Arc::new(AtomicBool::new(false));
        // Without audio the prepared processor is kept, idle, until the end.
        let (audio, idle_processor) = if o.audio {
            (
                Some(run_audio(processor, channels, Arc::clone(&stop))),
                None,
            )
        } else {
            (None, Some(processor))
        };
        let open_started = Arc::new(AtomicU64::new(0));
        let quit = Arc::new(AtomicBool::new(false));
        if let Some(dir) = &o.dumps {
            std::fs::create_dir_all(dir).unwrap();
            start_dumper(
                dir.clone(),
                o.dump_at.clone(),
                Arc::clone(&open_started),
                epoch,
                Arc::clone(&quit),
            );
        }
        let (w, h) = o.size;
        for n in 1..=o.opens {
            let top = Window::new(None, w + 40, h + 60);
            let container = Window::new(Some(&top), w, h);
            if !o.hidden {
                top.show();
            }
            let settle = hold(controller.as_mut(), Duration::from_millis(300));
            let parent = ParentWindow::Win32 {
                hwnd: container.0 as isize,
            };
            open_started.store(
                (epoch.elapsed().as_millis() as u64).max(1),
                Ordering::Release,
            );
            let began = Instant::now();
            let opened = controller.open_editor_scaled(parent, 1.0);
            let open_time = began.elapsed();
            open_started.store(0, Ordering::Release);
            let editor: Box<dyn PluginEditor> = match opened {
                Ok(editor) => editor,
                Err(e) => {
                    println!("open {n} FAILED after {}: {e}", ms(open_time));
                    continue;
                }
            };
            let began = Instant::now();
            let (ew, eh) = editor.size();
            container.resize(ew as i32, eh as i32);
            top.resize(ew as i32 + 40, eh as i32 + 60);
            if o.hidden {
                top.show();
            }
            let fit = began.elapsed();
            let first_pump = pump();
            let worst = hold(controller.as_mut(), o.hold);
            println!(
                "open {n}: open {} (editor {ew}x{eh}), fit+show {}, first pump {}, worst \
                 pump+idle in {:.1} s {} (settle before {})",
                ms(open_time),
                ms(fit),
                ms(first_pump),
                o.hold.as_secs_f64(),
                ms(worst),
                ms(settle)
            );
            let began = Instant::now();
            drop(editor);
            drop(container);
            drop(top);
            hold(controller.as_mut(), Duration::from_millis(300));
            println!("close {n}: {}", ms(began.elapsed()));
        }
        quit.store(true, Ordering::Release);
        stop.store(true, Ordering::Release);
        if let Some(audio) = audio {
            drop(audio.join().unwrap());
        }
        drop(idle_processor);
        drop(controller);
        ExitCode::SUCCESS
    }
}
