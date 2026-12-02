use alloc::{format, vec::Vec};
use core::time::Duration;
use rustaller_boot_core::{
    BOOT_MENU_KEYS, CONFIG_PATH, Config, Entry, InitrdLayout, KERNEL_HEADER_BYTES, KernelMode,
    MAX_CONFIG_BYTES, RECOVERY_CONFIG_PATH, verify_linux_kernel,
};
use uefi::{
    CString16, Handle, Result, Status, boot, cstr16, entry, println,
    proto::{
        console::{
            serial::{ControlBits, Serial},
            text::Key,
        },
        device_path::{
            DevicePath,
            build::{DevicePathBuilder, media::FilePath},
        },
        loaded_image::LoadedImage,
        media::file::{Directory, File, FileAttribute, FileInfo, FileMode, RegularFile},
    },
    runtime, system,
};

#[entry]
fn main() -> Status {
    if let Err(e) = uefi::helpers::init() {
        return e.status();
    }
    println!("RUSTALLER-BOOT-UEFI-1");
    match run() {
        Ok(()) => Status::SUCCESS,
        Err(e) => {
            println!("rustaller-boot: {}", e.status());
            e.status()
        }
    }
}

fn run() -> Result<()> {
    let mut byte = [0u8; 1];
    match runtime::get_variable(
        cstr16!("SecureBoot"),
        &runtime::VariableVendor::GLOBAL_VARIABLE,
        &mut byte,
    ) {
        Ok(([0], _)) => (),
        Err(e) if e.status() == Status::NOT_FOUND => (), // Variable absent on firmware without Secure Boot.
        _ => {
            println!("Secure Boot enabled or unreadable");
            return Err(Status::SECURITY_VIOLATION.into());
        }
    }
    let parent = boot::image_handle();
    let mut root = boot::get_image_file_system(parent)?.open_volume()?;
    let config = read_config(&mut root, CONFIG_PATH).or_else(|e| {
        println!(
            "{}: {}. Opening recovery configuration.",
            CONFIG_PATH,
            e.status()
        );
        read_config(&mut root, RECOVERY_CONFIG_PATH)
    })?;
    let mut serial = serial_console(&config);
    let entry = select(&config, &mut serial);
    let mut started = false;
    match attempt(&mut root, parent, &config, entry, &mut serial, &mut started) {
        Ok(()) => Ok(()),
        Err(error) => {
            report(&mut serial, &format!("{}: {}", entry.name, error.status()));
            // StartImage is the irreversible boundary: a returning application
            // may already have run code. Never guess that retry is safe then.
            if started {
                return Err(error);
            }
            let previous = config.fallback_entry(entry).ok_or(error)?;
            report(&mut serial, "Trying previous generation once");
            attempt(
                &mut root,
                parent,
                &config,
                previous,
                &mut serial,
                &mut started,
            )
            .inspect_err(|error| {
                report(
                    &mut serial,
                    &format!("{}: {}", previous.name, error.status()),
                );
            })
        }
    }
}

fn attempt(
    root: &mut Directory,
    parent: Handle,
    config: &Config,
    entry: &Entry,
    serial: &mut Option<boot::ScopedProtocol<Serial>>,
    started: &mut bool,
) -> Result<()> {
    report(
        serial,
        &format!("Booting {} ({})", entry.name, entry.kernel),
    );
    let kernel_path = filename(&entry.kernel)?;
    let mut kernel = open(root, &kernel_path)?;
    let kernel_size = file_size(&mut kernel)?;
    let mut header = [0u8; KERNEL_HEADER_BYTES];
    read_exact(&mut kernel, &mut header)?;
    let cmdline = config.cmdline().map_err(|_| Status::INVALID_PARAMETER)?;
    verify_linux_kernel(&header, kernel_size, KernelMode::Efi, cmdline.len()).map_err(|e| {
        report(serial, e.message());
        Status::UNSUPPORTED
    })?;
    drop(kernel);
    let stream = read_initrd(root, entry, serial)?;
    let options = CString16::try_from(cmdline.as_str()).map_err(|_| Status::INVALID_PARAMETER)?;
    crate::initrd::with_provider(stream, || {
        let child = load_kernel(parent, &kernel_path)?;
        let mut options_installed = false;
        let result = (|| {
            let mut image = boot::open_protocol_exclusive::<LoadedImage>(child)?;
            // The NUL-terminated UTF-16 buffer lives until StartImage returns.
            unsafe {
                image.set_load_options(options.as_ptr().cast(), options.num_bytes() as u32);
            }
            options_installed = true;
            drop(image);
            // Release the firmware serial device before control leaves the loader.
            serial.take();
            *started = true;
            boot::start_image(child)
        })();
        // StartImage normally unloads a returning application. If firmware
        // kept the handle and refuses to unload it, clear the borrowed pointer
        // or retain its backing allocation when the protocol cannot be opened.
        let cleanup = match boot::unload_image(child) {
            Ok(()) => Ok(()),
            Err(e) if *started && e.status() == Status::INVALID_PARAMETER => Ok(()),
            Err(e) => {
                if options_installed {
                    match boot::open_protocol_exclusive::<LoadedImage>(child) {
                        Ok(mut image) => unsafe {
                            image.set_load_options(core::ptr::null(), 0);
                        },
                        Err(_) => core::mem::forget(options),
                    }
                }
                println!("Unable to unload kernel image: {}", e.status());
                Err(e)
            }
        };
        result.and(cleanup)
    })
}

fn report(console: &mut Option<boot::ScopedProtocol<Serial>>, text: &str) {
    if let Some(serial) = console.as_mut() {
        let _ = serial.write(text.as_bytes());
        let _ = serial.write(b"\r\n");
    }
    println!("{text}");
}

fn read_config(root: &mut Directory, path: &str) -> Result<Config> {
    let mut file = open(root, &filename(path)?)?;
    let size = file_size(&mut file)?;
    if size == 0 || size > MAX_CONFIG_BYTES as u64 {
        return Err(Status::BAD_BUFFER_SIZE.into());
    }
    let mut text = zeroed(size as usize)?;
    read_exact(&mut file, &mut text)?;
    Config::parse(core::str::from_utf8(&text).map_err(|_| Status::INVALID_PARAMETER)?).map_err(
        |e| {
            println!("{}", e);
            Status::INVALID_PARAMETER.into()
        },
    )
}

fn load_kernel(parent: Handle, filename: &CString16) -> Result<Handle> {
    let device = boot::open_protocol_exclusive::<LoadedImage>(parent)?
        .device()
        .ok_or(Status::NOT_FOUND)?;
    let prefix = boot::open_protocol_exclusive::<DevicePath>(device)?;
    let mut bytes = Vec::new();
    let capacity = prefix
        .as_bytes()
        .len()
        .checked_add(filename.num_bytes())
        .and_then(|n| n.checked_add(4))
        .ok_or(Status::BAD_BUFFER_SIZE)?;
    bytes
        .try_reserve_exact(capacity)
        .map_err(|_| Status::OUT_OF_RESOURCES)?;
    let mut builder = DevicePathBuilder::with_vec(&mut bytes);
    for node in prefix.node_iter() {
        builder = builder.push(&node).map_err(|_| Status::BAD_BUFFER_SIZE)?;
    }
    let path = builder
        .push(&FilePath {
            path_name: filename,
        })
        .and_then(|b| b.finalize())
        .map_err(|_| Status::BAD_BUFFER_SIZE)?;
    drop(prefix);
    boot::load_image(
        parent,
        boot::LoadImageSource::FromDevicePath {
            device_path: path,
            boot_policy: uefi::proto::BootPolicy::ExactMatch,
        },
    )
}

fn filename(path: &str) -> Result<CString16> {
    CString16::try_from(path.replace('/', "\\").as_str())
        .map_err(|_| Status::INVALID_PARAMETER.into())
}
fn open(root: &mut Directory, path: &CString16) -> Result<RegularFile> {
    root.open(path, FileMode::Read, FileAttribute::empty())?
        .into_regular_file()
        .ok_or_else(|| Status::INVALID_PARAMETER.into())
}
fn read_exact(file: &mut RegularFile, mut buf: &mut [u8]) -> Result<()> {
    while !buf.is_empty() {
        let count = buf.len().min(1024 * 1024);
        let n = file.read(&mut buf[..count])?;
        if n == 0 || n > count {
            return Err(Status::DEVICE_ERROR.into());
        }
        buf = &mut buf[n..];
    }
    Ok(())
}
fn file_size(file: &mut RegularFile) -> Result<u64> {
    #[repr(align(8))]
    struct InfoBuffer([u8; 640]); // EFI_FILE_INFO plus one full FAT filename.
    let mut buffer = InfoBuffer([0; 640]);
    Ok(file
        .get_info::<FileInfo>(&mut buffer.0)
        .map_err(|e| e.status())?
        .file_size())
}

fn zeroed(size: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Status::OUT_OF_RESOURCES)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

fn read_initrd(
    root: &mut Directory,
    entry: &Entry,
    serial: &mut Option<boot::ScopedProtocol<Serial>>,
) -> Result<Vec<u8>> {
    let mut files = Vec::new();
    files
        .try_reserve_exact(entry.initrds.len())
        .map_err(|_| Status::OUT_OF_RESOURCES)?;
    let mut layout = InitrdLayout::default();
    for path in &entry.initrds {
        let mut file = open(root, &filename(path)?)?;
        let range = layout.append(file_size(&mut file)?).map_err(|e| {
            report(serial, e.message());
            Status::BAD_BUFFER_SIZE
        })?;
        files.push((file, range));
    }
    // Allocate once after validating every component; padding is already zero.
    let mut stream = zeroed(layout.size() as usize)?;
    for (mut file, range) in files {
        read_exact(
            &mut file,
            &mut stream[range.start as usize..range.end as usize],
        )?;
    }
    Ok(stream)
}

fn serial_console(cfg: &Config) -> Option<boot::ScopedProtocol<Serial>> {
    cfg.boot
        .serial
        .then(|| {
            let handle = boot::get_handle_for_protocol::<Serial>().ok()?;
            // A firmware console splitter can own the port. In that case ConIn/Out
            // already provides its configured redirection.
            let mut serial = boot::open_protocol_exclusive::<Serial>(handle).ok()?;
            let mut mode = *serial.io_mode();
            mode.baud_rate = cfg.boot.serial_baudrate.into();
            mode.timeout = 1000;
            serial.set_attributes(&mode).ok()?;
            Some(serial)
        })
        .flatten()
}

fn select<'a>(cfg: &'a Config, serial: &mut Option<boot::ScopedProtocol<Serial>>) -> &'a Entry {
    for (entry, key) in cfg.entries.iter().zip(BOOT_MENU_KEYS) {
        let line = format!(
            "[{}] {} {}{}\r\n",
            *key as char,
            entry.name,
            entry.version.as_deref().unwrap_or(""),
            if entry.name == cfg.boot.default {
                " (default)"
            } else {
                ""
            }
        );
        uefi::print!("{}", line);
        if let Some(port) = serial.as_mut() {
            let _ = port.write(line.as_bytes());
        }
    }
    for _ in 0..u32::from(cfg.boot.timeout_seconds) * 20 {
        let mut key = system::with_stdin(|s| match s.read_key() {
            Ok(Some(Key::Printable(c))) => u8::try_from(u16::from(c)).ok(),
            _ => None,
        });
        if key.is_none()
            && let Some(port) = serial.as_mut()
            && port
                .get_control_bits()
                .is_ok_and(|b| !b.contains(ControlBits::INPUT_BUFFER_EMPTY))
        {
            let mut byte = [0];
            if port.read(&mut byte).is_ok() {
                key = Some(byte[0]);
            }
        }
        if let Some(key) = key {
            if key == 13 {
                break;
            }
            if let Some(entry) = BOOT_MENU_KEYS
                .iter()
                .position(|b| *b == key)
                .and_then(|i| cfg.entries.get(i))
            {
                return entry;
            }
        }
        boot::stall(Duration::from_millis(50));
    }
    cfg.default_entry()
}
