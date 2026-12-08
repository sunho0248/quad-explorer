//! Directory enumeration and sort benchmark.
//! `fsbench make <dir> <n>`: create a new folder with n empty files (mixed Korean/English
//! names); fails if the folder already exists.
//! `fsbench <dir>`: time std::fs vs FindFirstFileExW vs GetFileInformationByHandleEx, then sorting.
use std::os::windows::ffi::OsStrExt;
use std::time::Instant;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Globalization::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::UI::Shell::StrCmpLogicalW;

const RUNS: usize = 5;

/// Names stay UTF-16, the form Windows returns and the renderers consume.
struct Entry {
    name: Box<[u16]>,
    size: u64,
    mtime: i64,
    attrs: u32,
}

fn wide(s: &std::path::Path) -> Vec<u16> {
    s.as_os_str().encode_wide().chain([0]).collect()
}

fn by_std(dir: &str) -> Vec<Entry> {
    use std::os::windows::fs::MetadataExt;
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            Entry {
                name: e.file_name().encode_wide().collect(),
                size: m.file_size(),
                mtime: m.last_write_time() as i64,
                attrs: m.file_attributes(),
            }
        })
        .collect()
}

fn by_find(dir: &str) -> Vec<Entry> {
    let pat = wide(&std::path::Path::new(dir).join("*"));
    let mut out = Vec::new();
    unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(
            pat.as_ptr(),
            FindExInfoBasic,
            &mut d as *mut _ as _,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        );
        assert!(h != INVALID_HANDLE_VALUE);
        loop {
            let n = d.cFileName.iter().position(|&c| c == 0).unwrap();
            let name = &d.cFileName[..n];
            if name != [46] && name != [46, 46] {
                out.push(Entry {
                    name: name.into(),
                    size: (d.nFileSizeHigh as u64) << 32 | d.nFileSizeLow as u64,
                    mtime: ((d.ftLastWriteTime.dwHighDateTime as u64) << 32
                        | d.ftLastWriteTime.dwLowDateTime as u64) as i64,
                    attrs: d.dwFileAttributes,
                });
            }
            if FindNextFileW(h, &mut d) == 0 {
                break;
            }
        }
        FindClose(h);
    }
    out
}

fn by_handle(dir: &str) -> Vec<Entry> {
    let p = wide(std::path::Path::new(dir));
    let mut out = Vec::new();
    unsafe {
        let h = CreateFileW(
            p.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        assert!(h != INVALID_HANDLE_VALUE);
        let mut buf = vec![0u64; 64 * 1024 / 8]; // 64 KiB, 8-byte aligned
        let mut class = FileFullDirectoryRestartInfo;
        while GetFileInformationByHandleEx(h, class, buf.as_mut_ptr() as _, 64 * 1024) != 0 {
            class = FileFullDirectoryInfo;
            let mut off = 0usize;
            loop {
                let info = &*((buf.as_ptr() as *const u8).add(off) as *const FILE_FULL_DIR_INFO);
                let name = std::slice::from_raw_parts(
                    info.FileName.as_ptr(),
                    info.FileNameLength as usize / 2,
                );
                if name != [46] && name != [46, 46] {
                    out.push(Entry {
                        name: name.into(),
                        size: info.EndOfFile as u64,
                        mtime: info.LastWriteTime,
                        attrs: info.FileAttributes,
                    });
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                off += info.NextEntryOffset as usize;
            }
        }
        assert_eq!(GetLastError(), ERROR_NO_MORE_FILES);
        CloseHandle(h);
    }
    out
}

fn time<T>(label: &str, mut f: impl FnMut() -> T) -> T {
    let mut v = Vec::new();
    let mut r = None;
    let mut load: f64 = 0.0;
    for _ in 0..RUNS {
        load = load.max(common::wait_until_quiet());
        let t = Instant::now();
        r = Some(f());
        v.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    v.sort_by(f64::total_cmp);
    println!("| {label} | {:.1} | {:.1} | {load:.0} |", v[RUNS / 2], v[0]);
    r.unwrap()
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a[0] == "make" {
        let n: usize = a[2].parse().unwrap();
        let dir = std::path::Path::new(&a[1]);
        // Refuse an existing folder, and never open an existing file: `make` only creates.
        std::fs::create_dir(dir).expect("target folder must not exist yet");
        for i in 0..n {
            let name = if i % 3 == 0 {
                format!("보고서 {i} 최종.xlsx")
            } else {
                format!("photo_{i}.jpg")
            };
            std::fs::File::create_new(dir.join(name)).unwrap();
        }
        return;
    }
    let dir = &a[0];
    println!(
        "| step ({} entries, {RUNS} runs, warm cache) | median ms | min ms | max background CPU % |\n|---|---|---|---|",
        by_find(dir).len()
    );
    time("std::fs::read_dir + metadata", || by_std(dir));
    time("FindFirstFileExW Basic + LARGE_FETCH", || by_find(dir));
    let entries = time("GetFileInformationByHandleEx FullDirectoryInfo 64K", || {
        by_handle(dir)
    });
    assert!(
        entries
            .iter()
            .all(|e| e.size == 0 && e.mtime > 0 && e.attrs != 0)
    );

    let names: Vec<Vec<u16>> = entries
        .iter()
        .map(|e| e.name.iter().copied().chain([0]).collect())
        .collect();
    time("sort: StrCmpLogicalW comparator", || {
        let mut v: Vec<&Vec<u16>> = names.iter().collect();
        v.sort_by(|a, b| unsafe { StrCmpLogicalW(a.as_ptr(), b.as_ptr()) }.cmp(&0));
        v.len()
    });
    let flags = LCMAP_SORTKEY | NORM_IGNORECASE | SORT_DIGITSASNUMBERS;
    let keys = time("sort keys: LCMapStringEx SORTKEY|DIGITSASNUMBERS", || {
        names
            .iter()
            .map(|n| unsafe {
                let len = LCMapStringEx(
                    std::ptr::null(),
                    flags,
                    n.as_ptr(),
                    -1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                );
                let mut k = vec![0u8; len as usize];
                LCMapStringEx(
                    std::ptr::null(),
                    flags,
                    n.as_ptr(),
                    -1,
                    k.as_mut_ptr() as _,
                    len,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                );
                k.into_boxed_slice()
            })
            .collect::<Vec<_>>()
    });
    let sorted = time("sort: by precomputed key (memcmp)", || {
        let mut idx: Vec<u32> = (0..keys.len() as u32).collect();
        idx.sort_unstable_by(|&a, &b| keys[a as usize].cmp(&keys[b as usize]));
        idx
    });
    // Same order as StrCmpLogicalW?
    let mut v: Vec<usize> = (0..names.len()).collect();
    v.sort_by(|&a, &b| unsafe { StrCmpLogicalW(names[a].as_ptr(), names[b].as_ptr()) }.cmp(&0));
    let same = v
        .iter()
        .zip(&sorted)
        .filter(|(a, b)| **a == **b as usize)
        .count();
    println!(
        "\nkey order matches StrCmpLogicalW at {same}/{} positions",
        names.len()
    );
    time("sort: by size (u64)", || {
        let mut idx: Vec<u32> = (0..entries.len() as u32).collect();
        idx.sort_unstable_by_key(|&i| (entries[i as usize].size, entries[i as usize].mtime));
        idx
    });
}
