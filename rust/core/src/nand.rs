use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use crate::engine::NandSource;

pub const PAGE: usize = 2048;
pub const DATA: usize = PAGE - 16;
pub const SYSTEM_PAGES: usize = 57_600;

struct Candidate {
    path: PathBuf,
    sort_key: Vec<String>,
}

/// Build the same page-oriented filesystem image as nand.py.
pub fn build_nand_image(system_dir: &Path) -> Result<Vec<u8>, String> {
    let mut image = Vec::new();
    build_nand_image_to(system_dir, &mut image)?;
    Ok(image)
}

/// Build the page-oriented image directly into a writer. This keeps the
/// normal runtime path from allocating the whole system partition first.
pub fn write_nand_image(system_dir: &Path, out: &Path) -> Result<(), String> {
    let file = File::create(out).map_err(|e| format!("create {}: {e}", out.display()))?;
    write_buffered(system_dir, file)
}

pub fn create_file_source(system_dir: &Path, cache_dir: &Path) -> Result<NandSource, String> {
    NandSource::generate_in(cache_dir, |file| write_buffered(system_dir, file))
}

fn write_buffered(system_dir: &Path, file: impl Write) -> Result<(), String> {
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    build_nand_image_to(system_dir, &mut writer)?;
    writer.flush().map_err(|e| format!("flush NAND image: {e}"))
}

fn build_nand_image_to(system_dir: &Path, writer: &mut impl Write) -> Result<usize, String> {
    let entries = python_rglob_star(system_dir)?;
    let mut image_len = 0usize;
    let mut parents: HashMap<PathBuf, u32> = HashMap::new();
    parents.insert(system_dir.to_path_buf(), 1);

    for (index, candidate) in entries.iter().enumerate() {
        let oid = 257u32 + index as u32;
        let metadata = fs::metadata(&candidate.path)
            .map_err(|e| format!("stat {}: {e}", candidate.path.display()))?;
        let directory = metadata.is_dir();

        let name = candidate
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("filename is not valid UTF-8: {}", candidate.path.display()))?;
        let name_bytes = name.as_bytes();
        if name_bytes.len() > 512 - 10 {
            return Err(format!(
                "filename is too long: {}",
                candidate.path.display()
            ));
        }

        let parent = candidate
            .path
            .parent()
            .ok_or_else(|| format!("path has no parent: {}", candidate.path.display()))?;
        let parent_oid = *parents.get(parent).ok_or_else(|| {
            format!(
                "parent object was not emitted before {}",
                candidate.path.display()
            )
        })?;

        let mut header = [0u8; 512];
        header[0..4].copy_from_slice(&(if directory { 3u32 } else { 1u32 }).to_le_bytes());
        header[4..8].copy_from_slice(&parent_oid.to_le_bytes());
        header[8..10].copy_from_slice(&0xffffu16.to_le_bytes());
        header[10..10 + name_bytes.len()].copy_from_slice(name_bytes);
        header[268..272]
            .copy_from_slice(&(if directory { 0o40755u32 } else { 0o100644u32 }).to_le_bytes());
        let size = if directory { 0u64 } else { metadata.len() };
        let size = u32::try_from(size)
            .map_err(|_| format!("file is too large: {}", candidate.path.display()))?;
        header[292..296].copy_from_slice(&size.to_le_bytes());

        put_page(writer, &mut image_len, oid, 0, &header)?;

        if directory {
            parents.insert(candidate.path.clone(), oid);
        } else {
            let mut file = File::open(&candidate.path)
                .map_err(|e| format!("open {}: {e}", candidate.path.display()))?;
            let mut block = [0u8; DATA];
            let mut chunk = 1u32;
            loop {
                let read = read_block(&mut file, &mut block)
                    .map_err(|e| format!("read {}: {e}", candidate.path.display()))?;
                if read == 0 {
                    break;
                }
                put_page(writer, &mut image_len, oid, chunk, &block[..read])?;
                chunk = chunk
                    .checked_add(1)
                    .ok_or_else(|| format!("too many file chunks: {}", candidate.path.display()))?;
            }
        }
    }

    if image_len > SYSTEM_PAGES * PAGE {
        return Err("system partition overflow".to_string());
    }
    Ok(image_len)
}

fn put_page(
    writer: &mut impl Write,
    image_len: &mut usize,
    oid: u32,
    chunk: u32,
    data: &[u8],
) -> Result<(), String> {
    if data.len() > DATA {
        return Err("NAND page data exceeds 2032 bytes".to_string());
    }
    let seq = 0x1000u32 + (*image_len / (64 * PAGE)) as u32;
    let mut page = [0xffu8; PAGE];
    page[..data.len()].copy_from_slice(data);
    let trailer_len = if chunk == 0 {
        0xffffu32
    } else {
        data.len() as u32
    };
    page[DATA..DATA + 4].copy_from_slice(&seq.to_le_bytes());
    page[DATA + 4..DATA + 8].copy_from_slice(&oid.to_le_bytes());
    page[DATA + 8..DATA + 12].copy_from_slice(&chunk.to_le_bytes());
    page[DATA + 12..DATA + 16].copy_from_slice(&trailer_len.to_le_bytes());
    writer
        .write_all(&page)
        .map_err(|e| format!("write NAND page: {e}"))?;
    *image_len += PAGE;
    Ok(())
}

fn read_block(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Reproduce Python 3.12 pathlib.Path.rglob('*') traversal and stable ordering.
///
/// Path.walk() uses a stack, pushing directory names in reverse order. The
/// recursive glob selector then visits each directory yielded by that walk and
/// emits its immediate children in raw scandir/read_dir order. Finally, Python
/// sorts by the lowercase path components; Rust's sort_by is stable, preserving
/// that raw order when names differ only by case.
fn python_rglob_star(root: &Path) -> Result<Vec<Candidate>, String> {
    let mut directories = Vec::<PathBuf>::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(directory) = stack.pop() {
        let mut child_directories = Vec::<std::ffi::OsString>::new();
        if let Ok(read_dir) = fs::read_dir(&directory) {
            for entry in read_dir {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(_) => continue,
                };
                if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                    child_directories.push(entry.file_name());
                }
            }
        }

        directories.push(directory.clone());
        for name in child_directories.into_iter().rev() {
            stack.push(directory.join(name));
        }
    }

    let mut candidates = Vec::<Candidate>::new();
    for directory in directories {
        if let Ok(read_dir) = fs::read_dir(&directory) {
            for entry in read_dir {
                let path = match entry {
                    Ok(entry) => entry.path(),
                    Err(_) => continue,
                };
                let relative = path.strip_prefix(root).map_err(|e| {
                    format!(
                        "cannot make {} relative to {}: {e}",
                        path.display(),
                        root.display()
                    )
                })?;
                let sort_key = relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
                    .collect();
                candidates.push(Candidate { path, sort_key });
            }
        }
    }

    candidates.sort_by(|left, right| left.sort_key.cmp(&right.sort_key));
    Ok(candidates)
}
