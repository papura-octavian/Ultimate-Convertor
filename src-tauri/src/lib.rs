mod data;
mod explorer;
mod formats;
mod images;
mod media;
mod pdf;
#[cfg(test)]
mod tests;

use base64::Engine;
use formats::Kind;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};

#[derive(Serialize)]
struct FileInfo {
    path: String,
    name: String,
    ext: String,
    size: u64,
    kind: Kind,
    targets: Vec<&'static str>,
    default_target: &'static str,
}

#[derive(Serialize)]
struct Inspected {
    files: Vec<FileInfo>,
    skipped: u32,
}

fn collect(path: PathBuf, meta: std::fs::Metadata, depth: u32, files: &mut Vec<FileInfo>, skipped: &mut u32) {
    if meta.is_dir() {
        if depth > 8 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&path) else { return };
        // On Windows the directory listing already carries the metadata, so no file is touched twice.
        let mut children: Vec<_> = entries
            .filter_map(|e| {
                let e = e.ok()?;
                let mut meta = e.metadata().ok()?;
                if meta.is_symlink() {
                    meta = std::fs::metadata(e.path()).ok()?;
                }
                Some((e.path(), meta))
            })
            .collect();
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (child, meta) in children {
            collect(child, meta, depth + 1, files, skipped);
        }
        return;
    }
    let ext = formats::ext_of(&path);
    let Some(kind) = formats::kind_of(&ext) else {
        *skipped += 1;
        return;
    };
    files.push(FileInfo {
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        size: meta.len(),
        targets: formats::targets(kind, &ext),
        default_target: formats::default_target(kind, &ext),
        ext,
        kind,
    });
}

/// Expands folders and keeps the files we can convert. Off the main thread: big folders take a while.
#[tauri::command]
async fn inspect(paths: Vec<String>) -> Result<Inspected, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut files = Vec::new();
        let mut skipped = 0;
        for p in paths.into_iter().map(PathBuf::from) {
            match std::fs::metadata(&p) {
                Ok(meta) => collect(p, meta, 0, &mut files, &mut skipped),
                Err(_) => skipped += 1,
            }
        }
        Inspected { files, skipped }
    })
    .await
    .map_err(|e| e.to_string())
}

/// A small preview as a data URL, or nothing for files without one.
#[tauri::command]
async fn thumbnail(path: String) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = Path::new(&path);
        let ext = formats::ext_of(p);
        let jpeg = match formats::kind_of(&ext)? {
            Kind::Image if formats::IMAGE_NATIVE.contains(&ext.as_str()) => images::thumbnail_jpeg(p).ok()?,
            Kind::Image => media::thumbnail_jpeg(p, false).ok()?,
            Kind::Video => media::thumbnail_jpeg(p, true).ok()?,
            _ => return None,
        };
        Some(format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg)))
    })
    .await
    .ok()
    .flatten()
}

#[derive(Deserialize, Clone)]
struct Job {
    id: u32,
    path: String,
    target: String,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Options {
    quality: u8,
    max_side: u32,
    out_dir: Option<String>,
    fast: bool,
    merge_pdf: bool,
    #[serde(default)]
    gpu: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct JobEvent {
    id: u32,
    state: &'static str,
    progress: f32,
    output: Option<String>,
    out_size: Option<u64>,
    error: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct BatchEvent {
    done: u32,
    failed: u32,
    canceled: u32,
    millis: u64,
}

#[derive(Default)]
struct Runner {
    running: AtomicBool,
    cancel: AtomicBool,
}

/// One unit of work: a single file, or several images merged into one PDF.
struct Task {
    jobs: Vec<Job>,
    target: String,
    output: PathBuf,
    heavy: bool,
}

/// `dir/stem.ext`, or `stem (2).ext` and so on when that is taken.
fn free_name(dir: &Path, stem: &str, ext: &str, input: &Path, taken: &mut HashSet<PathBuf>) -> PathBuf {
    let mut n = 1;
    loop {
        let name = if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") };
        let candidate = dir.join(name);
        if candidate != input && !candidate.exists() && !taken.contains(&candidate) {
            taken.insert(candidate.clone());
            return candidate;
        }
        n += 1;
    }
}

fn plan(jobs: Vec<Job>, opts: &Options) -> Vec<Task> {
    let mut taken = HashSet::new();
    let out_dir = opts.out_dir.as_ref().map(PathBuf::from);
    let out_for = |job: &Job, stem_suffix: &str, taken: &mut HashSet<PathBuf>| {
        let input = Path::new(&job.path);
        let dir = out_dir.clone().or_else(|| input.parent().map(Path::to_path_buf)).unwrap_or_default();
        let stem = input.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "output".into());
        free_name(&dir, &format!("{stem}{stem_suffix}"), &job.target, input, taken)
    };

    let mut tasks = Vec::new();
    let mut pdf_group: Vec<Job> = Vec::new();
    for job in jobs {
        let ext = formats::ext_of(Path::new(&job.path));
        let kind = formats::kind_of(&ext);
        if opts.merge_pdf && job.target == "pdf" && kind == Some(Kind::Image) {
            pdf_group.push(job);
            continue;
        }
        let heavy = kind == Some(Kind::Video) && !formats::is_audio_target(&job.target);
        let output = out_for(&job, "", &mut taken);
        tasks.push(Task { target: job.target.clone(), jobs: vec![job], output, heavy });
    }
    match pdf_group.len() {
        0 => {}
        1 => {
            let output = out_for(&pdf_group[0], "", &mut taken);
            tasks.push(Task { target: "pdf".into(), jobs: pdf_group, output, heavy: false });
        }
        n => {
            let output = out_for(&pdf_group[0], &format!(" + {}", n - 1), &mut taken);
            tasks.push(Task { target: "pdf".into(), jobs: pdf_group, output, heavy: false });
        }
    }
    tasks
}

/// Loads the pages of a PDF on several threads, in order.
fn pdf_pages(jobs: &[Job], opts: &Options, cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<Vec<pdf::Page>, String> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8).min(jobs.len());
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pages: Vec<Option<pdf::Page>> = jobs.iter().map(|_| None).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            let tx = tx.clone();
            let (next, failed) = (&next, &failed);
            s.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= jobs.len() || cancel.load(Ordering::Relaxed) || failed.load(Ordering::Relaxed) {
                    break;
                }
                let path = Path::new(&jobs[i].path);
                let page = std::panic::catch_unwind(|| pdf::Page::from_file(path, opts.max_side, opts.quality, opts.fast))
                    .unwrap_or_else(|_| Err("could not be read".into()));
                failed.fetch_or(page.is_err(), Ordering::Relaxed);
                let _ = tx.send((i, page));
            });
        }
        drop(tx);
        let mut done = 0;
        let mut reported = Instant::now();
        for (i, page) in rx {
            let page = page.map_err(|e| {
                let name = Path::new(&jobs[i].path).file_name().unwrap_or_default().to_string_lossy();
                if jobs.len() > 1 { format!("{name}: {e}") } else { e }
            })?;
            pages[i] = Some(page);
            done += 1;
            // Every report becomes one event per page, so keep them rare.
            if reported.elapsed() > Duration::from_millis(150) {
                progress(done as f32 / (jobs.len() + 1) as f32);
                reported = Instant::now();
            }
        }
        Ok::<(), String>(())
    })?;
    pages.into_iter().collect::<Option<Vec<_>>>().ok_or_else(|| "canceled".into())
}

fn run_task(task: &Task, opts: &Options, cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<(), String> {
    let input = Path::new(&task.jobs[0].path);
    let ext = formats::ext_of(input);
    let kind = formats::kind_of(&ext).ok_or("Unsupported file")?;
    let target = task.target.as_str();
    if let Some(dir) = task.output.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let settings = media::Settings { quality: opts.quality, max_side: opts.max_side, fast: opts.fast, gpu: opts.gpu };

    match kind {
        Kind::Image if target == "pdf" => {
            let pages = pdf_pages(&task.jobs, opts, cancel, progress)?;
            let file = std::fs::File::create(&task.output).map_err(|e| e.to_string())?;
            pdf::write(&pages, std::io::BufWriter::new(file)).map_err(|e| e.to_string())
        }
        Kind::Image if target == "avif" || formats::is_video_target(target) => {
            media::convert(input, &task.output, target, &settings, cancel, progress)
        }
        Kind::Image => {
            progress(-1.0);
            let mut image = images::load(input)?;
            image.img = images::fit(image.img, opts.max_side);
            images::save(image, target, opts.quality, &task.output)
        }
        Kind::Video | Kind::Audio => media::convert(input, &task.output, target, &settings, cancel, progress),
        Kind::Data => data::convert_data(input, &ext, target, &task.output),
        Kind::Document => data::markdown_to_html(input, &task.output),
    }
}

#[tauri::command]
fn convert(app: AppHandle, runner: State<'_, Arc<Runner>>, jobs: Vec<Job>, options: Options) -> Result<(), String> {
    if runner.running.swap(true, Ordering::SeqCst) {
        return Err("A conversion is already running".into());
    }
    runner.cancel.store(false, Ordering::SeqCst);
    let runner = Arc::clone(&runner);

    std::thread::spawn(move || {
        keep_awake(true);
        let started = Instant::now();
        let tasks = plan(jobs, &options);
        let (heavy, light): (Vec<Task>, Vec<Task>) = tasks.into_iter().partition(|t| t.heavy);
        let heavy = Mutex::new(VecDeque::from(heavy));
        let light = Mutex::new(VecDeque::from(light));
        let counts = Mutex::new((0u32, 0u32, 0u32));

        let emit = |task: &Task, state: &'static str, progress: f32, error: Option<String>| {
            let done = state == "done";
            let out_size = done.then(|| std::fs::metadata(&task.output).map(|m| m.len()).ok()).flatten();
            for job in &task.jobs {
                let _ = app.emit(
                    "job",
                    JobEvent {
                        id: job.id,
                        state,
                        progress,
                        output: done.then(|| task.output.to_string_lossy().into_owned()),
                        out_size,
                        error: error.clone(),
                    },
                );
            }
        };

        let worker = |queue: &Mutex<VecDeque<Task>>| loop {
            let Some(task) = queue.lock().unwrap().pop_front() else { break };
            if runner.cancel.load(Ordering::Relaxed) {
                emit(&task, "canceled", 0.0, None);
                counts.lock().unwrap().2 += task.jobs.len() as u32;
                continue;
            }
            emit(&task, "working", 0.0, None);
            let report = |p: f32| emit(&task, "working", p, None);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_task(&task, &options, &runner.cancel, &report)
            }))
            .unwrap_or_else(|_| Err("The converter crashed on this file".into()));
            let n = task.jobs.len() as u32;
            match result {
                Ok(()) => {
                    emit(&task, "done", 1.0, None);
                    counts.lock().unwrap().0 += n;
                }
                Err(e) if e == "canceled" => {
                    let _ = std::fs::remove_file(&task.output);
                    emit(&task, "canceled", 0.0, None);
                    counts.lock().unwrap().2 += n;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&task.output);
                    emit(&task, "error", 0.0, Some(e));
                    counts.lock().unwrap().1 += n;
                }
            }
        };

        // Video encoders already use every core, so only two run at once; everything else gets a thread per core.
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    worker(&heavy);
                    worker(&light);
                });
            }
            for _ in 0..cores.saturating_sub(2).max(1) {
                s.spawn(|| worker(&light));
            }
        });

        let (done, failed, canceled) = *counts.lock().unwrap();
        keep_awake(false);
        runner.running.store(false, Ordering::SeqCst);
        let _ = app.emit("batch", BatchEvent { done, failed, canceled, millis: started.elapsed().as_millis() as u64 });
    });
    Ok(())
}

#[tauri::command]
fn cancel(runner: State<'_, Arc<Runner>>) {
    runner.cancel.store(true, Ordering::SeqCst);
}

/// Keeps the PC from going to sleep in the middle of a long conversion. Applies to the calling thread.
fn keep_awake(on: bool) {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetThreadExecutionState(flags: u32) -> u32;
        }
        const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        unsafe { SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }) };
    }
    #[cfg(not(windows))]
    let _ = on;
}

/// Whether video can be encoded on the graphics card.
#[tauri::command]
async fn gpu_available() -> bool {
    tauri::async_runtime::spawn_blocking(media::has_nvenc).await.unwrap_or(false)
}

/// A file handed over from outside (Explorer menu, "Open with"), with the format picked there.
#[derive(Serialize, Clone, Debug, PartialEq)]
struct Incoming {
    path: String,
    target: Option<String>,
}

/// Explorer starts us once per selected file; they all end up here until the UI takes them.
#[derive(Default)]
struct Inbox(Mutex<Vec<Incoming>>);

/// `app.exe [--convert <format>] <path>...`
fn parse_args(args: impl IntoIterator<Item = String>) -> Vec<Incoming> {
    let mut target = None;
    let mut files = Vec::new();
    let mut args = args.into_iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--convert" {
            target = args.next();
        } else if !arg.starts_with("--") {
            files.push(Incoming { path: arg, target: target.clone() });
        }
    }
    files
}

#[tauri::command]
fn take_incoming(inbox: State<'_, Inbox>) -> Vec<Incoming> {
    std::mem::take(&mut *inbox.0.lock().unwrap())
}

#[tauri::command]
fn explorer_menu() -> bool {
    explorer::is_enabled()
}

#[tauri::command]
async fn set_explorer_menu(enabled: bool) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || explorer::set_enabled(enabled)).await.map_err(|e| e.to_string())?
}

pub fn run() {
    // The installer and uninstaller call these; no window.
    match std::env::args().nth(1).as_deref() {
        Some("--register") => {
            if explorer::wanted() {
                let _ = explorer::register();
            }
            return;
        }
        Some("--unregister") => {
            let _ = explorer::unregister();
            return;
        }
        _ => {}
    }

    use tauri_plugin_window_state::StateFlags;
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            app.state::<Inbox>().0.lock().unwrap().extend(parse_args(args));
            let _ = app.emit("incoming", ());
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(StateFlags::SIZE | StateFlags::POSITION | StateFlags::MAXIMIZED)
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Arc::new(Runner::default()))
        .manage(Inbox(Mutex::new(parse_args(std::env::args()))))
        .invoke_handler(tauri::generate_handler![
            inspect,
            thumbnail,
            convert,
            cancel,
            gpu_available,
            take_incoming,
            explorer_menu,
            set_explorer_menu
        ])
        // The window starts hidden and appears once the page is drawn, already at its saved size.
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Finished {
                let _ = webview.window().show();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while running Ultimate Convertor");

    app.run(|app, event| {
        // Closing mid-conversion: stop ffmpeg and let the workers delete their half-written files.
        if let RunEvent::Exit = event {
            let runner = app.state::<Arc<Runner>>();
            runner.cancel.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(5);
            while runner.running.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
}
