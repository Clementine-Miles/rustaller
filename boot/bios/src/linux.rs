use crate::{Result, fat::Fat, machine};
use alloc::{format, vec};
use core::ptr;
use rustaller_boot_core::{
    BIOS_LOAD_LIMIT, BIOS_PROTECTED_BASE, BOOT_MENU_KEYS, CONFIG_PATH, Config, Entry, InitrdLayout,
    KERNEL_HEADER_BYTES, KernelMode, MAX_CONFIG_BYTES, RECOVERY_CONFIG_PATH, verify_linux_kernel,
};

fn select(cfg: &Config) -> &Entry {
    if cfg.boot.serial {
        machine::serial_init(cfg.boot.serial_baudrate)
    }
    machine::message("RUSTALLER-BOOT-BIOS-1\r\n", cfg.boot.serial);
    for (e, k) in cfg.entries.iter().zip(BOOT_MENU_KEYS) {
        machine::message(
            &format!(
                "[{}] {} {}{}\r\n",
                *k as char,
                e.name,
                e.version.as_deref().unwrap_or(""),
                if e.name == cfg.boot.default {
                    " (default)"
                } else {
                    ""
                }
            ),
            cfg.boot.serial,
        )
    }
    for _ in 0..u32::from(cfg.boot.timeout_seconds) * 20 {
        let key = machine::key(cfg.boot.serial);
        if key == 13 {
            break;
        }
        if let Some(e) = BOOT_MENU_KEYS
            .iter()
            .position(|k| *k == key)
            .and_then(|i| cfg.entries.get(i))
        {
            return e;
        }
        machine::wait();
    }
    cfg.default_entry()
}
fn config(fat: &mut Fat, path: &str) -> Result<Config> {
    let file = fat.file(path)?;
    if file.size as usize > MAX_CONFIG_BYTES {
        return Err("oversize boot.toml");
    }
    let mut buf = vec![0; file.size as usize];
    fat.bytes(file, 0, &mut buf)?;
    Config::parse(core::str::from_utf8(&buf).map_err(|_| "boot.toml encoding")?)
        .map_err(|_| "invalid boot.toml")
}
pub fn boot(count: u32) -> Result<()> {
    const HEAP: u32 = 8 * 1024 * 1024;
    let map = machine::map(count)?;
    let heap = machine::allocate(map, HEAP, 4096, BIOS_PROTECTED_BASE, BIOS_LOAD_LIMIT, &[])?;
    machine::init_heap(heap, HEAP);
    // Stage 1 is still resident at 0x7c00. Its installer patches these
    // unaligned u64 fields only after validating the actual partition table.
    let mut fat = Fat::open(
        unsafe { ptr::read_unaligned((0x7c00 + 418) as *const u64) },
        unsafe { ptr::read_unaligned((0x7c00 + 426) as *const u64) },
    )?;
    let cfg = config(&mut fat, CONFIG_PATH).or_else(|e| {
        machine::message("Opening recovery configuration\r\n", true);
        config(&mut fat, RECOVERY_CONFIG_PATH).map_err(|_| e)
    })?;
    let entry = select(&cfg);
    match attempt(&mut fat, map, heap, HEAP, count, &cfg, entry) {
        Ok(()) => Ok(()),
        Err(error) => {
            machine::message(error, cfg.boot.serial);
            machine::message("\r\n", cfg.boot.serial);
            let previous = cfg.fallback_entry(entry).ok_or(error)?;
            machine::message("Trying previous generation once\r\n", cfg.boot.serial);
            attempt(&mut fat, map, heap, HEAP, count, &cfg, previous)
        }
    }
}

/// Every error here occurs before the irreversible protected-mode Linux jump.
/// Physical workspace allocation is stateless, so the failed attempt's ranges
/// can be overwritten without retaining references into them.
fn attempt(
    fat: &mut Fat,
    map: &[machine::Region],
    heap: u32,
    heap_size: u32,
    count: u32,
    cfg: &Config,
    entry: &Entry,
) -> Result<()> {
    machine::message(
        &format!("Booting {} ({})\r\n", entry.name, entry.kernel),
        cfg.boot.serial,
    );
    let kernel = fat.file(&entry.kernel)?;
    let mut header = [0u8; KERNEL_HEADER_BYTES];
    fat.bytes(kernel, 0, &mut header)?;
    let cmd = cfg.cmdline().map_err(|_| "invalid command line")?;
    let linux = verify_linux_kernel(&header, kernel.size.into(), KernelMode::Bios, cmd.len())
        .map_err(|e| e.message())?;
    let mut files = vec![];
    let mut layout = InitrdLayout::default();
    for path in &entry.initrds {
        let file = fat.file(path)?;
        let range = layout.append(file.size.into()).map_err(|e| e.message())?;
        files.push((range, file));
    }
    let total = layout.size();
    linux.verify_bios_initrd(total).map_err(|e| e.message())?;
    let init_size = linux.workspace;
    let minimum = linux.bios_minimum_address();
    // Below the advertised address, Linux can decompress outside the load
    // range. Try the preferred address, then higher E820 ranges if required.
    let used = [(heap, heap_size)];
    let place = |limit| {
        let dest = machine::allocate(map, init_size, linux.alignment, minimum, limit, &used)?;
        let rd = machine::allocate(
            map,
            total,
            4096,
            BIOS_PROTECTED_BASE,
            linux.initrd_limit,
            &[used[0], (dest, init_size)],
        )?;
        Ok((dest, rd))
    };
    let preferred_end = minimum + u64::from(init_size); // Bounded by verification.
    let (dest, rd) = place(preferred_end)
        .or_else(|_: &str| place(BIOS_LOAD_LIMIT))
        .or_else(|_| {
            // A high kernel range can block the only suitable initrd range.
            let rd = machine::allocate(
                map,
                total,
                4096,
                BIOS_PROTECTED_BASE,
                linux.initrd_limit,
                &used,
            )?;
            let dest = machine::allocate(
                map,
                init_size,
                linux.alignment,
                minimum,
                BIOS_LOAD_LIMIT,
                &[used[0], (rd, total)],
            )?;
            Ok((dest, rd))
        })?;
    let payload = unsafe { machine::ram(dest, linux.protected_size) };
    fat.bytes(kernel, linux.protected_offset, payload)?;
    let stream = unsafe { machine::ram(rd, total) };
    let mut end = 0;
    for (range, file) in files {
        let start = range.start as usize;
        stream[end..start].fill(0);
        end = range.end as usize;
        fat.bytes(file, 0, &mut stream[start..end])?;
    }
    let params = unsafe { machine::ram(0x6000, 4096) };
    params.fill(0);
    let header_end = linux.header_end;
    params[0x1f1..header_end].copy_from_slice(&header[0x1f1..header_end]);
    params[0x250..0x258].fill(0); // No external setup_data is supplied.
    params[0x210] = 0xff;
    for (i, n) in [(0x214, dest), (0x218, rd), (0x21c, total), (0x228, 0x7000)] {
        params[i..i + 4].copy_from_slice(&n.to_le_bytes());
    }
    params[0x1e8] = count as u8;
    unsafe {
        ptr::copy_nonoverlapping(
            map.as_ptr().cast::<u8>(),
            params.as_mut_ptr().add(0x2d0),
            map.len() * 20,
        );
    }
    params[6] = 3;
    params[7] = 80;
    params[14] = 25;
    params[15] = 1; // VGA text screen_info
    let line = unsafe { machine::ram(0x7000, cmd.len() as u32 + 1) };
    line[..cmd.len()].copy_from_slice(cmd.as_bytes());
    line[cmd.len()] = 0;
    machine::message("Starting Linux\r\n", cfg.boot.serial);
    // Protected-mode entry requires paging off, interrupts disabled, flat
    // GDT selectors 0x10/0x18 and ESI pointing at the zero page.
    unsafe { machine::enter_linux(dest) }
}
