use std::fs;
use std::io::{BufReader, BufWriter, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use anyhow::Result;
use glow::HasContext;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::ContextAttributesBuilder;
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::SurfaceAttributesBuilder;
use imgui::*;
use penumbra::*;
use raw_window_handle::HasWindowHandle;
use winit::event::{Event, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoop};
use winit::window::Window as WinitWindow;

enum AppCmd {
    Connect { da_path: PathBuf },
    Disconnect,
    ReadPcpt,
    FlashScatter { scatter_path: PathBuf, img_dir: PathBuf },
    WritePartition { partition: String, file_path: PathBuf },
    Format { partition: String },
    Remove { partition: String },
    UnlockBootloader,
    RelockBootloader,
    CustomOp { kind: CustomOpKind },
}

enum CustomOpKind {
    Read32 { addr: u32 },
    Write32 { addr: u32, val: u32 },
    Peek { addr: u32, size: usize },
    Poke { addr: u32, file_path: PathBuf },
}

enum AppEvent {
    Log(String),
    Progress { current: usize, total: usize },
    ProgressDone,
    Error(String),
    Partitions(Vec<Partition>),
    Connected,
    Disconnected,
    SeccfgResult(String),
    CustomResult(String),
    Done,
}

struct AppState {
    connected: bool,
    da_path: String,
    partitions: Vec<Partition>,
    flash_partition: String,
    flash_file: String,
    scatter_path: String,
    img_dir: String,
    custom_addr: String,
    custom_val: String,
    custom_file: String,
    log_lines: Vec<String>,
    log_scroll: bool,
    progress_curr: f32,
    progress_max: f32,
    progress_label: String,
    progress_active: bool,
    dragging: bool,
}

fn main() -> Result<()> {
    env_logger::init();

    let event_loop = EventLoop::new().unwrap();
    let window_attributes = WinitWindow::default_attributes()
        .with_decorations(false)
        .with_title("MTK Tool")
        .with_inner_size(winit::dpi::LogicalSize::new(900.0, 720.0));

    let config_template = ConfigTemplateBuilder::new().with_alpha_size(8);

    let (window, gl_config) = glutin_winit::DisplayBuilder::new()
        .with_window_attributes(Some(window_attributes))
        .build(&event_loop, config_template, |mut configs| configs.next().unwrap())
        .unwrap();

    let window = window.expect("No window created");

    let raw_handle = window.window_handle().unwrap().as_raw();
    let context_attrs = ContextAttributesBuilder::new().build(Some(raw_handle));
    let context = unsafe {
        gl_config.display().create_context(&gl_config, &context_attrs).unwrap()
    };

    let size = window.inner_size();
    let surface_attrs = SurfaceAttributesBuilder::<glutin::surface::WindowSurface>::new()
        .build(raw_handle, NonZeroU32::new(size.width).unwrap(), NonZeroU32::new(size.height).unwrap());
    let surface = unsafe {
        gl_config.display().create_window_surface(&gl_config, &surface_attrs).unwrap()
    };

    let context = context.make_current(&surface).unwrap();

    let gl = unsafe {
        glow::Context::from_loader_function(|s| {
            let c_str = std::ffi::CString::new(s).expect("Invalid function name");
            gl_config.display().get_proc_address(&c_str) as *const _
        })
    };

    let mut imgui = imgui::Context::create();
    imgui.set_ini_filename(None);
    let mut platform = imgui_winit_support::WinitPlatform::new(&mut imgui);
    platform.attach_window(imgui.io_mut(), &window, imgui_winit_support::HiDpiMode::Default);

    let mut renderer = imgui_glow_renderer::AutoRenderer::initialize(gl, &mut imgui).unwrap();

    let device_arc: Arc<Mutex<Option<Device>>> = Arc::new(Mutex::new(None));

    let (cmd_tx, cmd_rx) = mpsc::channel::<AppCmd>();
    let (event_tx, event_rx) = mpsc::channel::<AppEvent>();

    let mut state = AppState {
        connected: false,
        da_path: String::new(),
        partitions: Vec::new(),
        flash_partition: String::new(),
        flash_file: String::new(),
        scatter_path: String::new(),
        img_dir: String::new(),
        custom_addr: String::new(),
        custom_val: String::new(),
        custom_file: String::new(),
        log_lines: Vec::new(),
        log_scroll: false,
        progress_curr: 0.0,
        progress_max: 1.0,
        progress_label: String::new(),
        progress_active: false,
        dragging: false,
    };

    let mut last_frame = Instant::now();

    event_loop.run(move |event, elwt| {
        elwt.set_control_flow(ControlFlow::Poll);

        match &event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => elwt.exit(),
            Event::AboutToWait => window.request_redraw(),
            Event::WindowEvent { event: WindowEvent::RedrawRequested, .. } => {
                let now = Instant::now();
                let dt = now - last_frame;
                last_frame = now;
                imgui.io_mut().update_delta_time(dt);

                let dev = device_arc.clone();
                let ev_tx = event_tx.clone();
                while let Ok(cmd) = cmd_rx.try_recv() {
                    let d = dev.clone();
                    let tx = ev_tx.clone();
                    thread::spawn(move || {
                        if let Err(e) = handle_cmd(cmd, &d, &tx) {
                            let _ = tx.send(AppEvent::Error(format!("{:?}", e)));
                        }
                    });
                }

                while let Ok(ev) = event_rx.try_recv() {
                    match ev {
                        AppEvent::Log(msg) => {
                            state.log_lines.push(msg);
                            state.log_scroll = true;
                        }
                        AppEvent::Progress { current, total } => {
                            state.progress_curr = current as f32;
                            state.progress_max = total as f32;
                            state.progress_active = true;
                        }
                        AppEvent::ProgressDone => state.progress_active = false,
                        AppEvent::Error(msg) => {
                            state.log_lines.push(format!("[ERROR] {}", msg));
                            state.log_scroll = true;
                            state.progress_active = false;
                        }
                        AppEvent::Partitions(parts) => state.partitions = parts,
                        AppEvent::Connected => {
                            state.connected = true;
                            state.log_lines.push("Connected".into());
                            state.log_scroll = true;
                        }
                        AppEvent::Disconnected => {
                            state.connected = false;
                            state.partitions.clear();
                            state.log_lines.push("Disconnected".into());
                            state.log_scroll = true;
                        }
                        AppEvent::SeccfgResult(msg) => {
                            state.log_lines.push(msg);
                            state.log_scroll = true;
                        }
                        AppEvent::CustomResult(msg) => {
                            state.log_lines.push(msg);
                            state.log_scroll = true;
                        }
                        AppEvent::Done => {}
                    }
                }

                platform.prepare_frame(imgui.io_mut(), &window).unwrap();
                let ui = imgui.new_frame();
                render_ui(&ui, &mut state, &cmd_tx);
                let draw_data = imgui.render();
                let gl = renderer.gl_context();
                unsafe {
                    gl.clear_color(0.12, 0.12, 0.12, 1.0);
                    gl.clear(glow::COLOR_BUFFER_BIT);
                }
                renderer.render(&draw_data).unwrap();
                surface.swap_buffers(&context).unwrap();
            }
            _ => {}
        }

        platform.handle_event(imgui.io_mut(), &window, &event);
    })?;
    Ok(())
}

fn render_ui(ui: &Ui, state: &mut AppState, cmd_tx: &Sender<AppCmd>) {
    let main_size = ui.io().display_size;
    Window::new(ui, ImString::new("main"))
        .size(main_size, Condition::Always)
        .position([0.0, 0.0], Condition::Always)
        .flags(
            WindowFlags::NO_TITLE_BAR
                | WindowFlags::NO_RESIZE
                | WindowFlags::NO_MOVE
                | WindowFlags::NO_COLLAPSE
                | WindowFlags::NO_BRING_TO_FRONT_ON_FOCUS
                | WindowFlags::NO_NAV_FOCUS,
        )
        .build(|| {
            title_bar(ui, state);
            ui.separator();
            connection_panel(ui, state, cmd_tx);
            ui.separator();
            partitions_table(ui, state, cmd_tx);
            ui.separator();
            action_panel(ui, state, cmd_tx);
            ui.separator();
            custom_cmd_panel(ui, state, cmd_tx);
            ui.separator();
            if state.progress_active {
                let frac = if state.progress_max > 0.0 {
                    (state.progress_curr / state.progress_max).min(1.0)
                } else {
                    0.0
                };
                ProgressBar::new(frac)
                    .size([0.0, 0.0])
                    .overlay_text(&ImString::new(format!("{:.0}%", frac * 100.0)))
                    .build(ui);
            }
            ui.separator();
            log_panel(ui, state);
        });
}

fn title_bar(ui: &Ui, state: &mut AppState) {
    let avail = ui.window_content_region_width();
    let bar_h = 28.0;
    ui.child_window(ImString::new("title_bar"))
        .size([avail, bar_h])
        .border(false)
        .flags(WindowFlags::NO_SCROLLBAR)
        .build(|| {
            let cursor = ui.cursor_screen_pos();
            let mouse = ui.io().mouse_pos;
            let hover = mouse[0] >= cursor[0]
                && mouse[0] <= cursor[0] + avail
                && mouse[1] >= cursor[1]
                && mouse[1] <= cursor[1] + bar_h;
            if hover && ui.is_mouse_down(MouseButton::Left) {
                state.dragging = true;
            } else if !ui.is_mouse_down(MouseButton::Left) {
                state.dragging = false;
            }
            ui.same_line_with_pos(8.0);
            ui.text_colored([0.3, 0.6, 1.0, 1.0], ImString::new("MTK Tool"));
            ui.same_line_with_pos(avail - 50.0);
            if ui.small_button(ImString::new("x")) {
                std::process::exit(0);
            }
        });
}

fn connection_panel(ui: &Ui, state: &mut AppState, cmd_tx: &Sender<AppCmd>) {
    ui.text(ImString::new("Connection"));
    ui.separator();
    let mut da = state.da_path.clone();
    ui.input_text(ImString::new("DA File"), &mut da).build();
    state.da_path = da;
    ui.same_line();
    if !state.connected && ui.button_with_size(ImString::new("Connect"), [80.0, 22.0]) {
        let _ = cmd_tx.send(AppCmd::Connect { da_path: PathBuf::from(state.da_path.clone()) });
    }
    ui.same_line();
    if state.connected && ui.button_with_size(ImString::new("Disconnect"), [80.0, 22.0]) {
        let _ = cmd_tx.send(AppCmd::Disconnect);
    }
    ui.same_line();
    let c = if state.connected { [0.0, 1.0, 0.0, 1.0] } else { [1.0, 0.3, 0.3, 1.0] };
    let s = if state.connected { "Connected" } else { "Disconnected" };
    ui.text_colored(c, &ImString::new(format!("{}", s)));
}

fn partitions_table(ui: &Ui, state: &mut AppState, cmd_tx: &Sender<AppCmd>) {
    ui.text(ImString::new("Partitions (PGPT)"));
    ui.separator();
    if ui.button_with_size(ImString::new("Read PGPT"), [100.0, 24.0]) {
        let _ = cmd_tx.send(AppCmd::ReadPcpt);
    }
    let h = 24.0 + (state.partitions.len() as f32 * 20.0).min(200.0);
    ui.child_window(ImString::new("ptable"))
        .size([0.0, h])
        .border(true)
        .build(|| {
            if let Some(_t) = ui.begin_table_with_sizing(
                ImString::new("gpt"),
                4,
                TableFlags::BORDERS | TableFlags::ROW_BG | TableFlags::SCROLL_Y,
                [0.0, 0.0],
                0.0,
            ) {
                ui.table_setup_column(ImString::new("Name"));
                ui.table_setup_column(ImString::new("Size"));
                ui.table_setup_column(ImString::new("Address"));
                ui.table_setup_column(ImString::new("Type"));
                ui.table_headers_row();
                for p in &state.partitions {
                    ui.table_next_row();
                    ui.table_next_column();
                    ui.text(&p.name);
                    ui.table_next_column();
                    let sz = if p.size >= 1024 * 1024 {
                        format!("{:.1} MB", p.size as f64 / (1024.0 * 1024.0))
                    } else if p.size >= 1024 {
                        format!("{:.1} KB", p.size as f64 / 1024.0)
                    } else {
                        format!("{} B", p.size)
                    };
                    ui.text(&sz);
                    ui.table_next_column();
                    ui.text(format!("0x{:X}", p.address));
                    ui.table_next_column();
                    ui.text(p.kind.as_str());
                }
            }
        });
}

fn action_panel(ui: &Ui, state: &mut AppState, cmd_tx: &Sender<AppCmd>) {
    ui.text(ImString::new("Actions"));
    ui.separator();
    let mut p = state.flash_partition.clone();
    ui.input_text(ImString::new("Partition"), &mut p).build();
    state.flash_partition = p;
    ui.same_line();
    let mut f = state.flash_file.clone();
    ui.input_text(ImString::new("File"), &mut f).build();
    state.flash_file = f;

    if ui.button_with_size(ImString::new("Write Partition"), [120.0, 24.0]) {
        let _ = cmd_tx.send(AppCmd::WritePartition {
            partition: state.flash_partition.clone(),
            file_path: PathBuf::from(state.flash_file.clone()),
        });
    }
    ui.same_line();
    if ui.button_with_size(ImString::new("Format"), [80.0, 24.0]) {
        let _ = cmd_tx.send(AppCmd::Format { partition: state.flash_partition.clone() });
    }
    ui.same_line();
    if ui.button_with_size(ImString::new("Remove"), [80.0, 24.0]) {
        let _ = cmd_tx.send(AppCmd::Remove { partition: state.flash_partition.clone() });
    }
    ui.same_line();
    if ui.button_with_size(ImString::new("Unlock BL"), [100.0, 24.0]) {
        let _ = cmd_tx.send(AppCmd::UnlockBootloader);
    }
    ui.same_line();
    if ui.button_with_size(ImString::new("Relock BL"), [100.0, 24.0]) {
        let _ = cmd_tx.send(AppCmd::RelockBootloader);
    }

    ui.new_line();
    ui.separator();
    ui.text(ImString::new("Scatter Flash"));
    let mut sp = state.scatter_path.clone();
    ui.input_text(ImString::new("Scatter"), &mut sp).build();
    state.scatter_path = sp;
    let mut id = state.img_dir.clone();
    ui.input_text(ImString::new("Img Dir"), &mut id).build();
    state.img_dir = id;
    if ui.button_with_size(ImString::new("Flash Scatter"), [120.0, 24.0]) {
        let _ = cmd_tx.send(AppCmd::FlashScatter {
            scatter_path: PathBuf::from(state.scatter_path.clone()),
            img_dir: PathBuf::from(state.img_dir.clone()),
        });
    }
}

fn custom_cmd_panel(ui: &Ui, state: &mut AppState, cmd_tx: &Sender<AppCmd>) {
    ui.text(ImString::new("Custom Commands"));
    ui.separator();
    let mut a = state.custom_addr.clone();
    ui.input_text(ImString::new("Addr (hex)"), &mut a).build();
    state.custom_addr = a;
    ui.same_line();
    let mut v = state.custom_val.clone();
    ui.input_text(ImString::new("Val/Size (hex)"), &mut v).build();
    state.custom_val = v;
    ui.same_line();
    let mut cf = state.custom_file.clone();
    ui.input_text(ImString::new("File"), &mut cf).build();
    state.custom_file = cf;

    if ui.button_with_size(ImString::new("R32"), [50.0, 24.0]) {
        let addr = u32::from_str_radix(state.custom_addr.trim_start_matches("0x"), 16).unwrap_or(0);
        let _ = cmd_tx.send(AppCmd::CustomOp { kind: CustomOpKind::Read32 { addr } });
    }
    ui.same_line();
    if ui.button_with_size(ImString::new("W32"), [50.0, 24.0]) {
        let addr = u32::from_str_radix(state.custom_addr.trim_start_matches("0x"), 16).unwrap_or(0);
        let val = u32::from_str_radix(state.custom_val.trim_start_matches("0x"), 16).unwrap_or(0);
        let _ = cmd_tx.send(AppCmd::CustomOp { kind: CustomOpKind::Write32 { addr, val } });
    }
    ui.same_line();
    if ui.button_with_size(ImString::new("Peek"), [60.0, 24.0]) {
        let addr = u32::from_str_radix(state.custom_addr.trim_start_matches("0x"), 16).unwrap_or(0);
        let size = usize::from_str_radix(state.custom_val.trim_start_matches("0x"), 16).unwrap_or(0x100);
        let _ = cmd_tx.send(AppCmd::CustomOp { kind: CustomOpKind::Peek { addr, size } });
    }
    ui.same_line();
    if ui.button_with_size(ImString::new("Poke"), [60.0, 24.0]) {
        let addr = u32::from_str_radix(state.custom_addr.trim_start_matches("0x"), 16).unwrap_or(0);
        let _ = cmd_tx.send(AppCmd::CustomOp {
            kind: CustomOpKind::Poke {
                addr,
                file_path: PathBuf::from(state.custom_file.clone()),
            },
        });
    }
}

fn log_panel(ui: &Ui, state: &mut AppState) {
    ui.text(ImString::new("Log"));
    ui.separator();
    let avail = ui.content_region_avail();
    let h = (avail[1] - 10.0).max(60.0);
    ui.child_window(ImString::new("log_win"))
        .size([0.0, h])
        .border(true)
        .always_vertical_scrollbar(true)
        .build(|| {
            for l in &state.log_lines {
                ui.text(l);
            }
            if state.log_scroll {
                ui.set_scroll_here_y_with_ratio(1.0);
                state.log_scroll = false;
            }
        });
}

fn handle_cmd(cmd: AppCmd, dev: &Arc<Mutex<Option<Device>>>, ev: &Sender<AppEvent>) -> Result<()> {
    match cmd {
        AppCmd::Connect { da_path } => {
            let _ = ev.send(AppEvent::Log("Finding MTK port...".into()));
            let rt = tokio::runtime::Runtime::new()?;
            let mtk_port = rt.block_on(async {
                loop {
                    if let Some(p) = find_mtk_port() {
                        return p;
                    }
                }
            });
            let _ = ev.send(AppEvent::Log(format!("Port: {}", mtk_port.get_port_name())));

            let da_data = fs::read(&da_path)?;
            let mut device = DeviceBuilder::default()
                .with_mtk_port(mtk_port)
                .with_da_data(da_data)
                .build()?;

            let _ = ev.send(AppEvent::Log("Initializing...".into()));
            device.init()?;
            let _ = ev.send(AppEvent::Log("Entering DA mode...".into()));
            device.enter_da_mode()?;

            let parts = device.get_partitions();
            let _ = ev.send(AppEvent::Log(format!("Partitions: {}", parts.len())));
            let _ = ev.send(AppEvent::Partitions(parts));
            let _ = ev.send(AppEvent::Connected);

            let mut lock = dev.lock().unwrap();
            *lock = Some(device);
        }
        AppCmd::Disconnect => {
            let mut lock = dev.lock().unwrap();
            *lock = None;
            let _ = ev.send(AppEvent::Disconnected);
        }
        AppCmd::ReadPcpt => {
            let _ = ev.send(AppEvent::Log("Reading PGPT...".into()));
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                let mut data = Vec::new();
                {
                    let mut w = BufWriter::new(&mut data);
                    device.read_partition("PGPT", &mut w, |c, t| {
                        let _ = ev.send(AppEvent::Progress { current: c, total: t });
                    })?;
                }
                let _ = ev.send(AppEvent::ProgressDone);
                match Gpt::parse(&data) {
                    Ok(gpt) => {
                        let _ = ev.send(AppEvent::Log(format!("PGPT valid: {}", gpt.is_valid())));
                    }
                    Err(e) => {
                        let _ = ev.send(AppEvent::Log(format!("PGPT parse: {:?}", e)));
                    }
                }
                let parts = device.get_partitions();
                let count = parts.len();
                let _ = ev.send(AppEvent::Partitions(parts));
                let _ = ev.send(AppEvent::Log(format!("Got {} partitions", count)));
            }
        }
        AppCmd::FlashScatter { scatter_path, img_dir } => {
            let _ = ev.send(AppEvent::Log("Parsing scatter...".into()));
            let text = fs::read_to_string(&scatter_path)?;
            let entries = parse_scatter(&text);
            let _ = ev.send(AppEvent::Log(format!("Scatter entries: {}", entries.len())));
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                for (i, (name, offset, size, file)) in entries.iter().enumerate() {
                    let path = img_dir.join(file);
                    if !path.exists() {
                        let _ = ev.send(AppEvent::Log(format!("Skip {}: {:?} not found", name, path)));
                        continue;
                    }
                    let _ = ev.send(AppEvent::Log(format!("[{}] Flashing {}...", i + 1, name)));
                    let data = fs::read(&path)?;
                    let mut r = BufReader::new(data.as_slice());
                    device.write_partition(name, &mut r, |c, t| {
                        let _ = ev.send(AppEvent::Progress { current: c, total: t });
                    })?;
                    let _ = ev.send(AppEvent::ProgressDone);
                }
                let _ = ev.send(AppEvent::Log("Scatter flash complete".into()));
            }
        }
        AppCmd::WritePartition { partition, file_path } => {
            let _ = ev.send(AppEvent::Log(format!("Writing {}...", partition)));
            let data = fs::read(&file_path)?;
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                let data_len = data.len();
                let mut r = BufReader::new(data.as_slice());
                device.write_partition(&partition, &mut r, |c, t| {
                    let _ = ev.send(AppEvent::Progress { current: c, total: t });
                })?;
                let _ = ev.send(AppEvent::ProgressDone);
                let _ = ev.send(AppEvent::Log(format!("Wrote {} bytes to {}", data_len, partition)));
            }
        }
        AppCmd::Format { partition } => {
            let _ = ev.send(AppEvent::Log(format!("Formatting {}...", partition)));
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                device.format(&partition, |c, t| {
                    let _ = ev.send(AppEvent::Progress { current: c, total: t });
                })?;
                let _ = ev.send(AppEvent::ProgressDone);
                let _ = ev.send(AppEvent::Log(format!("Formatted {}", partition)));
            }
        }
        AppCmd::Remove { partition } => {
            let _ = ev.send(AppEvent::Log(format!("Erasing {}...", partition)));
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                device.erase_partition(&partition, |c, t| {
                    let _ = ev.send(AppEvent::Progress { current: c, total: t });
                })?;
                let _ = ev.send(AppEvent::ProgressDone);
                let _ = ev.send(AppEvent::Log(format!("Erased {}", partition)));
            }
        }
        AppCmd::UnlockBootloader => {
            let _ = ev.send(AppEvent::Log("Unlocking bootloader...".into()));
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                match device.set_seccfg_lock_state(LockFlag::Unlock) {
                    Some(_) => {
                        let _ = ev.send(AppEvent::Log("Bootloader unlocked! Power cycle device.".into()));
                    }
                    None => {
                        let _ = ev.send(AppEvent::Log("Unlock failed (device may not support it)".into()));
                    }
                }
            }
            let _ = ev.send(AppEvent::ProgressDone);
        }
        AppCmd::RelockBootloader => {
            let _ = ev.send(AppEvent::Log("Relocking bootloader...".into()));
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                match device.set_seccfg_lock_state(LockFlag::Lock) {
                    Some(_) => {
                        let _ = ev.send(AppEvent::Log("Bootloader relocked! Power cycle device.".into()));
                    }
                    None => {
                        let _ = ev.send(AppEvent::Log("Relock failed (device may not support it)".into()));
                    }
                }
            }
            let _ = ev.send(AppEvent::ProgressDone);
        }
        AppCmd::CustomOp { kind } => {
            let mut lock = dev.lock().unwrap();
            if let Some(ref mut device) = *lock {
                match kind {
                    CustomOpKind::Read32 { addr } => {
                        let mut buf = [0u8; 4];
                        let result = {
                            let mut w = BufWriter::new(&mut buf as &mut [u8]);
                            device.peek(addr, 4, &mut w, |_, _| {})
                        };
                        match result {
                            Ok(_) => {
                                let val = u32::from_le_bytes(buf);
                                let _ = ev.send(AppEvent::CustomResult(format!("R32 0x{:X} = 0x{:X}", addr, val)));
                            }
                            Err(e) => {
                                let _ = ev.send(AppEvent::Error(format!("R32 failed: {:?}", e)));
                            }
                        }
                    }
                    CustomOpKind::Write32 { addr, val } => {
                        let buf = val.to_le_bytes();
                        let mut r = BufReader::new(&buf as &[u8]);
                        match device.poke(addr, 4, &mut r, |_, _| {}) {
                            Ok(_) => {
                                let _ = ev.send(AppEvent::CustomResult(format!("W32 0x{:X} = 0x{:X}", addr, val)));
                            }
                            Err(e) => {
                                let _ = ev.send(AppEvent::Error(format!("W32 failed: {:?}", e)));
                            }
                        }
                    }
                    CustomOpKind::Peek { addr, size } => {
                        let mut buf = Vec::new();
                        let result = {
                            let mut w = BufWriter::new(&mut buf);
                            device.peek(addr, size, &mut w, |c, t| {
                                let _ = ev.send(AppEvent::Progress { current: c, total: t });
                            })
                        };
                        match result {
                            Ok(_) => {
                                let hex = buf.iter().take(64).map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
                                let _ = ev.send(AppEvent::CustomResult(format!("Peek {} bytes at 0x{:X}: {}", size, addr, hex)));
                            }
                            Err(e) => {
                                let _ = ev.send(AppEvent::Error(format!("Peek failed: {:?}", e)));
                            }
                        }
                        let _ = ev.send(AppEvent::ProgressDone);
                    }
                    CustomOpKind::Poke { addr, file_path } => {
                        let data = fs::read(&file_path)?;
                        let sz = data.len();
                        let mut r = BufReader::new(data.as_slice());
                        match device.poke(addr, sz, &mut r, |c, t| {
                            let _ = ev.send(AppEvent::Progress { current: c, total: t });
                        }) {
                            Ok(_) => {
                                let _ = ev.send(AppEvent::CustomResult(format!("Poked {} bytes to 0x{:X}", sz, addr)));
                            }
                            Err(e) => {
                                let _ = ev.send(AppEvent::Error(format!("Poke failed: {:?}", e)));
                            }
                        }
                        let _ = ev.send(AppEvent::ProgressDone);
                    }
                }
            }
        }
    }
    Ok(())
}

fn parse_scatter(text: &str) -> Vec<(String, u64, u64, String)> {
    let mut entries = Vec::new();
    let mut current_name = String::new();
    let mut current_offset = 0u64;
    let mut current_size = 0u64;
    let mut current_file = String::new();
    let mut in_block = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(";") {
            continue;
        }
        if trimmed.ends_with('{') {
            current_name = trimmed.trim_end_matches('{').trim().to_string();
            in_block = true;
            current_offset = 0;
            current_size = 0;
            current_file.clear();
            continue;
        }
        if trimmed == "}" {
            if in_block && !current_name.is_empty() && current_size > 0 {
                entries.push((current_name.clone(), current_offset, current_size, current_file.clone()));
            }
            in_block = false;
            current_name.clear();
            continue;
        }
        if in_block {
            if let Some(val) = trimmed.strip_prefix("linear_start_addr") {
                if let Some(eq) = val.find('=') {
                    let addr_str = val[eq + 1..].trim().trim_end_matches(';').trim();
                    current_offset = parse_hex_or_dec(addr_str);
                }
            } else if let Some(val) = trimmed.strip_prefix("partition_size") {
                if let Some(eq) = val.find('=') {
                    let size_str = val[eq + 1..].trim().trim_end_matches(';').trim();
                    current_size = parse_hex_or_dec(size_str);
                }
            } else if let Some(val) = trimmed.strip_prefix("file") {
                if let Some(eq) = val.find('=') {
                    let file_str = val[eq + 1..].trim().trim_end_matches(';').trim();
                    current_file = file_str.trim_matches('"').to_string();
                }
            }
        }
    }
    entries
}

fn parse_hex_or_dec(s: &str) -> u64 {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).unwrap_or(0)
    } else {
        s.parse::<u64>().unwrap_or(0)
    }

}
