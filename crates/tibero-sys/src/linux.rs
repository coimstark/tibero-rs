//! Finding the vendor's other libraries on Linux.
//!
//! `libtbcli.so` needs ten more libraries, some of which need each other. The vendor
//! recorded the directory of its build machine in them, so the system loader finds them only
//! through `LD_LIBRARY_PATH`, which cannot be set from inside a program.
//!
//! The loader does, however, also search the directories recorded in the object that asked
//! for a library. So a very small shared object is written that contains nothing but "I need
//! `libtbcli.so`, look in this directory", and the loader does the rest.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const MACHINE: u16 = if cfg!(target_arch = "aarch64") { 183 } else { 62 };

/// Loads `library` with everything it needs from its own directory. It then stays loaded.
/// Failing is not an error here: the reason appears when the library itself is opened.
pub(crate) fn preload(library: &Path) {
    if !cfg!(all(target_pointer_width = "64", target_endian = "little")) {
        return;
    }
    let Ok(library) = library.canonicalize() else { return };
    let (Some(directory), Some(name)) = (library.parent(), library.file_name()) else { return };
    let directory = directory.as_os_str().as_bytes();
    // These have a meaning in a search path.
    if directory.iter().any(|byte| b":;$".contains(byte)) {
        return;
    }
    let object = object(directory, name.as_bytes());
    if let Ok(path) = temporary_file(&object) {
        if let Ok(opened) = crate::open_library(&path) {
            std::mem::forget(opened);
        }
        let _ = std::fs::remove_file(path);
    }
}

fn temporary_file(content: &[u8]) -> std::io::Result<PathBuf> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let path = std::env::temp_dir().join(format!("tibero-{}-{now}.so", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.write(true).create_new(true).open(&path)?.write_all(content)?;
    Ok(path)
}

/// An ELF shared object without code: a header, three program headers, the dynamic section,
/// one empty symbol and the strings.
fn object(directory: &[u8], name: &[u8]) -> Vec<u8> {
    const HEADER: u64 = 64;
    const PROGRAM: u64 = 56;
    const DYNAMIC: u64 = HEADER + 3 * PROGRAM;
    const ENTRIES: u64 = 7;
    const SYMBOL: u64 = DYNAMIC + ENTRIES * 16;
    const STRINGS: u64 = SYMBOL + 24;

    let strings = [b"\0", name, b"\0", directory, b"\0"].concat();
    let total = STRINGS + strings.len() as u64;
    let mut out = Vec::with_capacity(total as usize);
    // 64 bits, little-endian, version 1.
    out.extend([0x7F, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend(3u16.to_le_bytes()); // shared object
    out.extend(MACHINE.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    for value in [0, HEADER, 0] {
        out.extend(u64::to_le_bytes(value)); // entry point, program headers, section headers
    }
    out.extend(0u32.to_le_bytes());
    for value in [HEADER as u16, PROGRAM as u16, 3, 64, 0, 0] {
        out.extend(value.to_le_bytes());
    }
    // Readable and writable, never executable. The loader changes addresses in the dynamic section.
    let mut program = |kind: u32, offset: u64, size: u64, align: u64| {
        out.extend(kind.to_le_bytes());
        out.extend(6u32.to_le_bytes());
        for value in [offset, offset, offset, size, size, align] {
            out.extend(value.to_le_bytes());
        }
    };
    program(1, 0, total, 0x10000); // PT_LOAD
    program(2, DYNAMIC, ENTRIES * 16, 8); // PT_DYNAMIC
    program(0x6474_E551, 0, 0, 16); // PT_GNU_STACK: without it an executable stack is requested
    let dynamic: [(u64, u64); ENTRIES as usize] = [
        (1, 1),                      // DT_NEEDED
        (15, 2 + name.len() as u64), // DT_RPATH
        (5, STRINGS),                // DT_STRTAB
        (10, strings.len() as u64),  // DT_STRSZ
        (6, SYMBOL),                 // DT_SYMTAB
        (11, 24),                    // DT_SYMENT
        (0, 0),
    ];
    for (tag, value) in dynamic {
        out.extend(tag.to_le_bytes());
        out.extend(value.to_le_bytes());
    }
    out.extend([0; 24]);
    out.extend(strings);
    out
}

#[cfg(test)]
mod tests {
    /// Any library serves; the C library is always there. Its directory name proves nothing,
    /// but the loader must accept the object.
    #[test]
    fn the_loader_accepts_the_object() {
        let path = super::temporary_file(&super::object(b"/nonexistent", b"libc.so.6")).unwrap();
        let opened = crate::open_library(&path);
        std::fs::remove_file(path).unwrap();
        opened.unwrap();
    }
}
