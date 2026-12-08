//! Comprehensive unit and adversarial acceptance tests for PR 4 file operations
//! (docs/architecture.md §3).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use qx_win::file_ops::{
    FILE_ATTRIBUTE_READONLY, OpenAccess, ReparseKind, ShareMode, VolumeStreamSupport,
    create_hard_link, create_junction, create_relative_file_exclusive, create_symlink,
    delete_by_handle_posix, encrypt_file, enumerate_streams, get_reparse_point_raw,
    is_process_elevated, open_existing_dir_follow, open_relative_existing,
    open_relative_stream_existing, open_root_no_follow, query_attribute_tag, query_basic_info,
    read_handle, set_basic_info, set_custom_guid_reparse_point, set_sparse_file_size,
};
use qx_win::shell_ops::{
    NukeDialogAutoClicker, ShellDeleteEvent, ShellRecycleResult, cleanup_recycled_test_item,
    query_recycle_bin,
};
use qx_win::{LiveCounters, WideCString};

use crate::file_op_queue::{FileOpEvent, FileOpQueue, FileOpRequest};
use crate::file_ops::{
    ConflictChoice, ConflictDecision, CreatedDestRecord, FileOpOptions, FileOpPrompt,
    FileOpTestHooks, NonRecyclableDecision, PartialMoveReason, PromptReply, ReadOnlyDecision,
    SimpleCallbacks, SkipReason, SourceSnapshotAfter, SourceSnapshotBefore, Step4Decision,
    StreamManifestEntry, WrittenStreamManifest, alloc_op_id, classify_recycle_results,
    cleanup_unmoved_destination_copies, cleanup_unmoved_destination_copies_cancellable, copy_items,
    create_new_folder, decide_source_delete, move_items, permanent_delete, recycle_bin_delete,
    rename_entry, rename_entry_verified, snapshot_item_identity,
};
use crate::{TEST_COUNTER_LOCK, WidePath};

struct TempRoot {
    dir: PathBuf,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TempRoot {
    fn create(tag: &str) -> Self {
        let lock = TEST_COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::create_unlocked(tag, Some(lock))
    }

    fn create_child_only(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "qx-fops-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn create_unlocked(tag: &str, lock: Option<std::sync::MutexGuard<'static, ()>>) -> Self {
        let dir = Self::create_child_only(tag);
        Self {
            dir,
            _lock: lock
                .unwrap_or_else(|| TEST_COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner())),
        }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        // Safely remove temp dir without following any junctions inside it.
        if let Ok(wp) = WidePath::from_os_str(self.dir.as_os_str())
            && let Ok(ext) = wp.extended_cstr()
            && let Ok(h) =
                open_root_no_follow(&ext, OpenAccess::DirHoldDelete, ShareMode::ReadWrite, false)
        {
            let _ = qx_win::file_ops::delete_owned_dir_tree_by_handle(h);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn wp(p: &Path) -> WidePath {
    WidePath::from_os_str(p.as_os_str()).unwrap()
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn ext_cstr(p: &Path) -> WideCString {
    wp(p).extended_cstr().unwrap()
}

fn write_ads(file_path: &Path, stream_name: &str, data: &[u8]) {
    // Open the named stream directly (`\\?\path:stream:$DATA`) without opening the main stream for
    // writing, matching how an external process adds a new ADS while the main stream is locked.
    let mut full = file_path.as_os_str().to_os_string();
    full.push(stream_name);
    fs::write(PathBuf::from(full), data).unwrap();
}

fn read_ads(file_path: &Path, stream_name: &str) -> Option<Vec<u8>> {
    let parent = wp(file_path.parent()?);
    let name = w(file_path.file_name()?.to_str()?);
    let ph = open_existing_dir_follow(
        &parent.extended_cstr().ok()?,
        OpenAccess::DirHold,
        ShareMode::All,
    )
    .ok()?;
    let fh =
        open_relative_existing(&ph, &name, OpenAccess::FileRead, ShareMode::All, false).ok()?;
    let sh =
        open_relative_stream_existing(&fh, &w(stream_name), OpenAccess::StreamRead, ShareMode::All)
            .ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read_handle(&sh, &mut buf).ok()?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Some(out)
}

fn read_dir_ads(dir_path: &Path, stream_name: &str) -> Option<Vec<u8>> {
    let dh = open_root_no_follow(
        &ext_cstr(dir_path),
        OpenAccess::DirHold,
        ShareMode::All,
        false,
    )
    .ok()?;
    let sh =
        open_relative_stream_existing(&dh, &w(stream_name), OpenAccess::StreamRead, ShareMode::All)
            .ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read_handle(&sh, &mut buf).ok()?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Some(out)
}

fn retarget_junction(link_path: &Path, new_target: &Path) {
    let h = open_root_no_follow(
        &ext_cstr(link_path),
        OpenAccess::FileDeleteOnly,
        ShareMode::All,
        false,
    )
    .unwrap();
    delete_by_handle_posix(&h).unwrap();
    drop(h);
    create_junction(&ext_cstr(link_path), &w(&new_target.to_string_lossy())).unwrap();
}

fn set_readonly_attr(path: &Path, readonly: bool) {
    let h = open_root_no_follow(
        &ext_cstr(path),
        OpenAccess::FileDeleteOnly,
        ShareMode::All,
        false,
    )
    .unwrap();
    let mut info = query_basic_info(&h).unwrap();
    if readonly {
        info.attrs |= FILE_ATTRIBUTE_READONLY;
    } else {
        info.attrs &= !FILE_ATTRIBUTE_READONLY;
    }
    set_basic_info(&h, &info).unwrap();
}

fn default_prompt(p: FileOpPrompt) -> PromptReply {
    match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Skip,
            apply_to_all: false,
        }),
        FileOpPrompt::ReadOnly { .. } => PromptReply::ReadOnly(ReadOnlyDecision {
            clear_readonly: false,
            apply_to_all: false,
            cancel: false,
        }),
        FileOpPrompt::NonRecyclable { .. } => {
            PromptReply::NonRecyclable(NonRecyclableDecision::SkipAll)
        }
    }
}

// =================================================================================================
// 1. Basic operations, conflicts, unbuffered I/O, and FileOpQueue
// =================================================================================================

#[test]
fn new_folder_and_rename_including_case_only_and_no_clobber() {
    let root = TempRoot::create("basic-rn");
    let created = create_new_folder(&wp(root.path()), &w("Alpha")).unwrap();
    assert!(root.path().join("Alpha").is_dir());
    assert_eq!(created, wp(&root.path().join("Alpha")));
    // Duplicate new folder must fail cleanly.
    assert!(create_new_folder(&wp(root.path()), &w("Alpha")).is_err());
    // Invalid characters rejected.
    assert!(create_new_folder(&wp(root.path()), &w(r"bad\name")).is_err());
    assert!(create_new_folder(&wp(root.path()), &w("bad:name")).is_err());

    fs::write(root.path().join("report.txt"), b"v1").unwrap();
    fs::write(root.path().join("other.txt"), b"v2").unwrap();

    // Case-only rename succeeds and preserves content.
    rename_entry(&wp(root.path()), &w("report.txt"), &w("REPORT.txt")).unwrap();
    let st = qx_win::fs::stat_entry_with_name(&ext_cstr(&root.path().join("report.txt")))
        .unwrap()
        .unwrap();
    assert_eq!(
        String::from_utf16_lossy(&st.exact_name.unwrap()),
        "REPORT.txt"
    );
    assert_eq!(fs::read(root.path().join("REPORT.txt")).unwrap(), b"v1");

    // Renaming onto a distinct existing file must fail without clobbering it.
    assert!(rename_entry(&wp(root.path()), &w("REPORT.txt"), &w("other.txt")).is_err());
    assert_eq!(fs::read(root.path().join("REPORT.txt")).unwrap(), b"v1");
    assert_eq!(fs::read(root.path().join("other.txt")).unwrap(), b"v2");
}

#[test]
fn copy_and_move_conflict_overwrite_skip_rename_and_apply_to_all() {
    let root = TempRoot::create("conflict");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    for (name, body) in [
        ("a.txt", b"new-a"),
        ("b.txt", b"new-b"),
        ("c.txt", b"new-c"),
    ] {
        fs::write(src.join(name), body).unwrap();
        fs::write(dst.join(name), format!("old-{name}")).unwrap();
    }

    // Individual choices: Overwrite a.txt, Skip b.txt, Rename c.txt.
    let prompts_seen = Arc::new(AtomicUsize::new(0));
    let ps = Arc::clone(&prompts_seen);
    let mut cb = SimpleCallbacks::new(move |p| {
        let idx = ps.fetch_add(1, Ordering::Relaxed);
        match p {
            FileOpPrompt::Conflict { .. } => {
                let choice = match idx {
                    0 => ConflictChoice::Overwrite,
                    1 => ConflictChoice::Skip,
                    _ => ConflictChoice::Rename,
                };
                PromptReply::Conflict(ConflictDecision {
                    choice,
                    apply_to_all: false,
                })
            }
            _ => default_prompt(p),
        }
    });
    let items = vec![
        (wp(&src), w("a.txt")),
        (wp(&src), w("b.txt")),
        (wp(&src), w("c.txt")),
    ];
    let rep = copy_items(
        alloc_op_id(),
        &items,
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert_eq!(prompts_seen.load(Ordering::Relaxed), 3);
    assert_eq!(rep.succeeded, 2);
    assert_eq!(rep.skipped.len(), 1);
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"new-a");
    assert_eq!(fs::read(dst.join("b.txt")).unwrap(), b"old-b.txt");
    assert_eq!(fs::read(dst.join("c.txt")).unwrap(), b"old-c.txt");
    assert_eq!(fs::read(dst.join("c (2).txt")).unwrap(), b"new-c");

    // Apply-to-all Rename across all 3 items must prompt ONLY ONCE.
    let prompts2 = Arc::new(AtomicUsize::new(0));
    let p2 = Arc::clone(&prompts2);
    let mut cb2 = SimpleCallbacks::new(move |_| {
        p2.fetch_add(1, Ordering::Relaxed);
        PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Rename,
            apply_to_all: true,
        })
    });
    let rep2 = copy_items(
        alloc_op_id(),
        &items,
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb2,
        0,
    );
    assert_eq!(prompts2.load(Ordering::Relaxed), 1);
    assert_eq!(rep2.succeeded, 3);
    assert_eq!(fs::read(dst.join("a (2).txt")).unwrap(), b"new-a");
    assert_eq!(fs::read(dst.join("b (2).txt")).unwrap(), b"new-b");
    assert_eq!(fs::read(dst.join("c (3).txt")).unwrap(), b"new-c");

    // Copying a folder into its own descendant must be refused cleanly.
    let nested = src.join("sub");
    fs::create_dir(&nested).unwrap();
    let mut cb3 = SimpleCallbacks::new(default_prompt);
    let self_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("src"))],
        &wp(&nested),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb3,
        0,
    );
    assert_eq!(self_rep.succeeded, 0);
    assert_eq!(self_rep.skipped.len(), 1);
    assert_eq!(self_rep.skipped[0].reason, SkipReason::CannotMoveIntoSelf);
}

#[test]
fn unbuffered_io_copy_and_move_non_sector_aligned_byte_identical() {
    let root = TempRoot::create("unbuf-op");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    // 4096 * 5 + 317 bytes (non-sector-aligned) with unbuffered threshold lowered to 4096.
    let payload: Vec<u8> = (0..(4096 * 5 + 317))
        .map(|i| ((i * 73) % 251) as u8)
        .collect();
    fs::write(src.join("large.bin"), &payload).unwrap();
    write_ads(&src.join("large.bin"), ":meta:$DATA", b"sidecar-tag");

    let opts = FileOpOptions {
        unbuffered_threshold_bytes: 4096,
        force_cross_volume: true,
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("large.bin"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert!(
        rep.failed.is_empty() && rep.partial_moves.is_empty(),
        "{rep:?}"
    );
    assert_eq!(rep.succeeded, 1);
    assert!(!src.join("large.bin").exists());
    assert_eq!(fs::read(dst.join("large.bin")).unwrap(), payload);
    assert_eq!(
        read_ads(&dst.join("large.bin"), ":meta:$DATA").unwrap(),
        b"sidecar-tag"
    );
}

#[test]
fn file_op_queue_runs_fifo_prompts_and_returns_counters_to_baseline() {
    let root = TempRoot::create("queue");
    let before = LiveCounters::snapshot();
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("x.txt"), b"fresh").unwrap();
    fs::write(dst.join("x.txt"), b"stale").unwrap();

    {
        let wakes = Arc::new(AtomicUsize::new(0));
        let w_c = Arc::clone(&wakes);
        let mut q = FileOpQueue::new(move || {
            w_c.fetch_add(1, Ordering::Relaxed);
        });
        let (op_id, _cancel) = q.submit(
            FileOpRequest::Copy {
                items: vec![(wp(&src), w("x.txt"))],
                dst_dir: wp(&dst),
            },
            FileOpOptions::default(),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut done = None;
        while std::time::Instant::now() < deadline {
            while let Some(ev) = q.try_recv() {
                match ev {
                    FileOpEvent::Prompt(p) => {
                        p.reply(PromptReply::Conflict(ConflictDecision {
                            choice: ConflictChoice::Overwrite,
                            apply_to_all: false,
                        }));
                    }
                    FileOpEvent::Completed(rep) => {
                        done = Some(*rep);
                    }
                    _ => {}
                }
            }
            if done.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let rep = done.expect("queue op did not finish");
        assert_eq!(rep.op_id, op_id);
        assert_eq!(rep.succeeded, 1);
        assert_eq!(fs::read(dst.join("x.txt")).unwrap(), b"fresh");
        assert!(wakes.load(Ordering::Relaxed) > 0);
    }

    assert_eq!(LiveCounters::snapshot(), before);
}

// =================================================================================================
// 2. Links, unknown name-surrogate reparse tags, and swapped parents (§3 lines 403–417)
// =================================================================================================

#[test]
fn junction_permanent_delete_and_copy_never_traverse_outside_target() {
    let root = TempRoot::create("junction");
    let outside = root.path().join("outside");
    let tree = root.path().join("tree");
    let copy_dst = root.path().join("copy_dst");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&tree).unwrap();
    fs::create_dir(&copy_dst).unwrap();

    fs::write(outside.join("secret.bin"), b"MUST_STAY_BYTE_IDENTICAL").unwrap();
    fs::write(tree.join("local.txt"), b"inside").unwrap();
    create_junction(
        &ext_cstr(&tree.join("link_out")),
        &w(&outside.to_string_lossy()),
    )
    .unwrap();

    // Copy of `tree` into `copy_dst` must recreate a junction, NOT copy `secret.bin` into a folder!
    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        &wp(&copy_dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(copy_rep.failed.is_empty(), "{copy_rep:?}");
    let copied_link = copy_dst.join("tree").join("link_out");
    let copied_h = open_root_no_follow(
        &ext_cstr(&copied_link),
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    let tag = query_attribute_tag(&copied_h).unwrap();
    assert_eq!(tag.reparse_kind(), ReparseKind::MountPoint);
    // Reparse buffer matches original junction target.
    let orig_h = open_root_no_follow(
        &ext_cstr(&tree.join("link_out")),
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    assert_eq!(
        get_reparse_point_raw(&copied_h).unwrap(),
        get_reparse_point_raw(&orig_h).unwrap()
    );
    drop(copied_h);
    drop(orig_h);

    // Permanent delete of `tree` must remove `tree` + its junction and leave `outside` byte-identical!
    let del_rep = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(del_rep.failed.is_empty(), "{del_rep:?}");
    assert!(!tree.exists());
    assert!(outside.is_dir());
    assert_eq!(
        fs::read(outside.join("secret.bin")).unwrap(),
        b"MUST_STAY_BYTE_IDENTICAL"
    );
}

#[test]
fn symlink_copy_and_delete_never_follow_target() {
    let root = TempRoot::create("symlink");
    let outside = root.path().join("outside");
    let tree = root.path().join("tree");
    let dst = root.path().join("dst");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&tree).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(outside.join("target.txt"), b"TARGET_BYTES").unwrap();

    let link_path = tree.join("sym_out");
    if create_symlink(
        &ext_cstr(&link_path),
        &WideCString::new(&outside.to_string_lossy()).unwrap(),
        true,
    )
    .is_err()
    {
        // Symlink creation requires Developer Mode or elevation; skip gracefully if unavailable.
        return;
    }

    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(copy_rep.failed.is_empty(), "{copy_rep:?}");
    let copied_sym = dst.join("tree").join("sym_out");
    let h = open_root_no_follow(
        &ext_cstr(&copied_sym),
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    assert_eq!(
        query_attribute_tag(&h).unwrap().reparse_kind(),
        ReparseKind::Symlink
    );
    drop(h);

    let del_rep = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(del_rep.failed.is_empty(), "{del_rep:?}");
    assert!(!tree.exists());
    assert_eq!(
        fs::read(outside.join("target.txt")).unwrap(),
        b"TARGET_BYTES"
    );
}

#[test]
fn unknown_name_surrogate_reparse_tag_never_traversed_on_copy_or_delete() {
    let root = TempRoot::create("unknown-tag");
    let tree = root.path().join("tree");
    let dst = root.path().join("dst");
    fs::create_dir(&tree).unwrap();
    fs::create_dir(&dst).unwrap();

    // Non-Microsoft custom reparse tag with bit 29 (IsReparseTagNameSurrogate) set.
    const CUSTOM_SURROGATE_TAG: u32 = 0x2000_9999;
    let custom_dir = tree.join("opaque_surrogate");
    fs::create_dir(&custom_dir).unwrap();
    let h = open_root_no_follow(
        &ext_cstr(&custom_dir),
        OpenAccess::ReparseWriteDelete,
        ShareMode::All,
        false,
    )
    .unwrap();
    let guid: [u8; 16] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        0x01,
    ];
    if let Err(err) = set_custom_guid_reparse_point(&h, CUSTOM_SURROGATE_TAG, guid, b"opaque") {
        if !is_process_elevated() {
            // §3 line 408: locally skipped when not elevated; CI runners are elevated.
            return;
        }
        panic!("FSCTL_SET_REPARSE_POINT failed while elevated: {err}");
    }
    assert_eq!(
        query_attribute_tag(&h).unwrap().reparse_kind(),
        ReparseKind::UnknownSurrogate(CUSTOM_SURROGATE_TAG)
    );
    drop(h);

    // Copy must NOT traverse it and must skip & report it as UnknownNameSurrogate.
    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(
        copy_rep
            .skipped
            .iter()
            .any(|s| s.reason == SkipReason::UnknownNameSurrogate(CUSTOM_SURROGATE_TAG)),
        "{copy_rep:?}"
    );
    assert!(!dst.join("tree").join("opaque_surrogate").exists());

    // Delete must remove the link itself without trying to enumerate inside it.
    let del_rep = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(del_rep.failed.is_empty(), "{del_rep:?}");
    assert!(!tree.exists());
}

#[test]
fn parent_swapped_after_verification_blocked_and_swapped_child_skipped() {
    let root = TempRoot::create("swap");
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("protected.txt"), b"DO_NOT_TOUCH").unwrap();

    // Part 1: Hook pauses right after subfolder `sub` is opened and verified. Attempting to rename
    // `sub` away and replace it with a junction MUST fail with a sharing violation because `sub`
    // is held open without `FILE_SHARE_DELETE`.
    let tree1 = root.path().join("tree1");
    let sub1 = tree1.join("sub");
    fs::create_dir_all(&sub1).unwrap();
    fs::write(sub1.join("inner.txt"), b"bye").unwrap();

    let rename_failed_as_expected = Arc::new(AtomicBool::new(false));
    let rf_c = Arc::clone(&rename_failed_as_expected);
    let sub1_c = sub1.clone();
    let moved_away = root.path().join("moved_away");
    let outside_c = outside.clone();

    let opts1 = FileOpOptions {
        hooks: FileOpTestHooks {
            after_dir_verified: Some(Arc::new(move |path_u16| {
                let p = String::from_utf16_lossy(path_u16);
                if p.ends_with(r"\tree1\sub") {
                    let res = fs::rename(&sub1_c, &moved_away);
                    if res.is_err() {
                        rf_c.store(true, Ordering::Release);
                    } else {
                        let _ =
                            create_junction(&ext_cstr(&sub1_c), &w(&outside_c.to_string_lossy()));
                    }
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let del1 = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree1"))],
        Arc::new(AtomicBool::new(false)),
        &opts1,
        &mut cb,
        0,
    );
    assert!(
        rename_failed_as_expected.load(Ordering::Acquire),
        "held ancestor directory must reject rename with sharing violation"
    );
    assert!(del1.failed.is_empty(), "{del1:?}");
    assert!(!tree1.exists());
    assert_eq!(
        fs::read(outside.join("protected.txt")).unwrap(),
        b"DO_NOT_TOUCH"
    );

    // Part 2: Even if a swap happens BEFORE the child subfolder is opened (between listing the
    // parent and opening `sub`), relative `NtCreateFile(FILE_OPEN_REPARSE_POINT)` + tag/FileId
    // verification detects the swap, NEVER reaches the junction's target, and reports it skipped!
    let tree2 = root.path().join("tree2");
    let sub2 = tree2.join("sub");
    fs::create_dir_all(&sub2).unwrap();
    fs::write(sub2.join("inner.txt"), b"x").unwrap();

    let swapped_once = Arc::new(AtomicBool::new(false));
    let sw_c = Arc::clone(&swapped_once);
    let sub2_c = sub2.clone();
    let parked = root.path().join("parked_sub2");
    let outside_c2 = outside.clone();

    let opts2 = FileOpOptions {
        hooks: FileOpTestHooks {
            before_child_open: Some(Arc::new(move |path_u16| {
                let p = String::from_utf16_lossy(path_u16);
                if p.ends_with(r"\tree2\sub") && !sw_c.swap(true, Ordering::AcqRel) {
                    fs::rename(&sub2_c, &parked).unwrap();
                    create_junction(&ext_cstr(&sub2_c), &w(&outside_c2.to_string_lossy())).unwrap();
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let del2 = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree2"))],
        Arc::new(AtomicBool::new(false)),
        &opts2,
        &mut cb,
        0,
    );
    assert!(swapped_once.load(Ordering::Acquire));
    assert!(
        del2.skipped
            .iter()
            .any(|s| s.reason == SkipReason::ParentSwappedOrIdChanged),
        "{del2:?}"
    );
    assert_eq!(
        fs::read(outside.join("protected.txt")).unwrap(),
        b"DO_NOT_TOUCH",
        "outside target must stay byte-identical!"
    );
}

// =================================================================================================
// 3. Writing destination: hard links, EFS, and temp cleanup on cancel (§3 lines 443–450)
// =================================================================================================

#[test]
fn hard_link_overwrite_preserves_outside_link_byte_for_byte() {
    let root = TempRoot::create("hardlink");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let outside = root.path().join("outside");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::create_dir(&outside).unwrap();

    fs::write(src.join("doc.bin"), b"NEW_OVERWRITE_CONTENT_12345").unwrap();
    fs::write(dst.join("doc.bin"), b"OLD_HARDLINKED_DATA").unwrap();
    create_hard_link(
        &ext_cstr(&outside.join("linked_copy.bin")),
        &ext_cstr(&dst.join("doc.bin")),
    )
    .unwrap();

    let mut cb = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: false,
        }),
        _ => default_prompt(p),
    });
    let rep = copy_items(
        alloc_op_id(),
        &[(wp(&src), w("doc.bin"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert_eq!(rep.succeeded, 1);
    assert_eq!(
        fs::read(dst.join("doc.bin")).unwrap(),
        b"NEW_OVERWRITE_CONTENT_12345"
    );
    assert_eq!(
        fs::read(outside.join("linked_copy.bin")).unwrap(),
        b"OLD_HARDLINKED_DATA",
        "outside hard link must retain old bytes verbatim!"
    );
}

#[test]
fn efs_encrypted_file_is_skipped_without_creating_dest_or_temp() {
    let root = TempRoot::create("efs");
    let src = root.path().join("src");
    let dst_copy = root.path().join("dst_copy");
    let dst_move = root.path().join("dst_move");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst_copy).unwrap();
    fs::create_dir(&dst_move).unwrap();

    const MARKER: &[u8] = b"QX_EFS_SECRET_PLAINTEXT_MARKER_987654321";
    let efs_file = src.join("secret.txt");
    fs::write(&efs_file, MARKER).unwrap();
    if encrypt_file(&ext_cstr(&efs_file)).is_err() {
        // EFS is unavailable on Windows Home; runs on Windows Server CI runners (§3 line 449).
        return;
    }

    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(&src), w("secret.txt"))],
        &wp(&dst_copy),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert_eq!(copy_rep.succeeded, 0);
    assert_eq!(copy_rep.skipped.len(), 1);
    assert_eq!(copy_rep.skipped[0].reason, SkipReason::EncryptedEfs);
    assert_eq!(fs::read_dir(&dst_copy).unwrap().count(), 0);

    let move_opts = FileOpOptions {
        force_cross_volume: true,
        ..Default::default()
    };
    let move_rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("secret.txt"))],
        &wp(&dst_move),
        Arc::new(AtomicBool::new(false)),
        &move_opts,
        &mut cb,
        0,
    );
    assert_eq!(move_rep.succeeded, 0);
    assert_eq!(move_rep.skipped.len(), 1);
    assert_eq!(move_rep.skipped[0].reason, SkipReason::EncryptedEfs);
    assert_eq!(fs::read_dir(&dst_move).unwrap().count(), 0);
    assert!(efs_file.exists(), "EFS source must remain intact");
}

#[test]
fn cancel_during_copy_deletes_temp_file_leaving_clean_destination() {
    let root = TempRoot::create("cancel-copy");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("big.dat"), vec![0xABu8; 1024 * 1024]).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let c_hook = Arc::clone(&cancel);
    let opts = FileOpOptions {
        hooks: FileOpTestHooks {
            during_copy_stream: Some(Arc::new(move |_| {
                c_hook.store(true, Ordering::Release);
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = copy_items(
        alloc_op_id(),
        &[(wp(&src), w("big.dat"))],
        &wp(&dst),
        cancel,
        &opts,
        &mut cb,
        0,
    );
    assert!(rep.cancelled);
    assert_eq!(rep.succeeded, 0);
    assert_eq!(
        fs::read_dir(&dst).unwrap().count(),
        0,
        "temp file must be deleted through its handle on cancel"
    );
}

// =================================================================================================
// 4. Cross-volume Move & Step 4 adversarial tests (§3 lines 493–514)
// =================================================================================================

#[test]
fn step4_decision_unit_test_all_injected_metadata_cases() {
    let main_entry = |sz: u64| StreamManifestEntry::new(&w("::$DATA"), sz);
    let ads_entry = |name: &str, sz: u64| StreamManifestEntry::new(&w(name), sz);

    let before_ntfs = SourceSnapshotBefore {
        main_size: 100,
        change_time: 5000,
        last_write_time: 4000,
        volume_streams: VolumeStreamSupport::Supported,
    };
    let manifest =
        WrittenStreamManifest::new(100, vec![main_entry(100), ads_entry(":z:$DATA", 12)]);
    let matching_after = SourceSnapshotAfter {
        main_size: 100,
        change_time: 5000,
        last_write_time: 4000,
        streams: Some(vec![ads_entry(":Z:$DATA", 12), main_entry(100)]),
    };

    // Happy path (case-insensitive stream name match, exact ChangeTime & size).
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &matching_after),
        Step4Decision::DeleteSource
    );

    // 1. Changed main size -> keep source.
    let mut changed_size = matching_after.clone();
    changed_size.main_size = 101;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &changed_size),
        Step4Decision::KeepSource(PartialMoveReason::SizeChanged)
    );

    // 2. Changed ChangeTime -> keep source.
    let mut changed_ct = matching_after.clone();
    changed_ct.change_time = 5001;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &changed_ct),
        Step4Decision::KeepSource(PartialMoveReason::ChangeTimeChanged)
    );

    // 3. Missing ChangeTime (0) on NTFS -> keep source.
    let mut zero_ct = matching_after.clone();
    zero_ct.change_time = 0;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &zero_ct),
        Step4Decision::KeepSource(PartialMoveReason::ChangeTimeUnavailable)
    );

    // 4. Changed stream list (added stream not in written manifest) -> keep source.
    let mut added_stream = matching_after.clone();
    added_stream.streams = Some(vec![
        main_entry(100),
        ads_entry(":z:$DATA", 12),
        ads_entry(":sneaky:$DATA", 4),
    ]);
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &added_stream),
        Step4Decision::KeepSource(PartialMoveReason::StreamSetChanged)
    );

    // 5. Stream resized vs written manifest -> keep source.
    let mut resized_stream = matching_after.clone();
    resized_stream.streams = Some(vec![main_entry(100), ads_entry(":z:$DATA", 13)]);
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &resized_stream),
        Step4Decision::KeepSource(PartialMoveReason::StreamSetChanged)
    );

    // 6. Stream list unreadable (`None`) -> keep source.
    let mut unreadable_streams = matching_after.clone();
    unreadable_streams.streams = None;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &unreadable_streams),
        Step4Decision::KeepSource(PartialMoveReason::StreamListUnavailable)
    );

    // 7. Unknown volume stream support -> keep source.
    let before_unknown = SourceSnapshotBefore {
        volume_streams: VolumeStreamSupport::Unknown,
        ..before_ntfs
    };
    assert_eq!(
        decide_source_delete(&before_unknown, &manifest, &matching_after),
        Step4Decision::KeepSource(PartialMoveReason::StreamListUnavailable)
    );

    // 8. FAT without streams: changed last_write_time or missing last_write_time -> keep source;
    //    unchanged size + nonzero last_write_time -> delete source (§3 line 479).
    let before_fat = SourceSnapshotBefore {
        main_size: 100,
        change_time: 0,
        last_write_time: 4000,
        volume_streams: VolumeStreamSupport::Unsupported,
    };
    let manifest_fat = WrittenStreamManifest::new(100, vec![main_entry(100)]);
    let fat_changed_mtime = SourceSnapshotAfter {
        main_size: 100,
        change_time: 0,
        last_write_time: 4002,
        streams: None,
    };
    assert_eq!(
        decide_source_delete(&before_fat, &manifest_fat, &fat_changed_mtime),
        Step4Decision::KeepSource(PartialMoveReason::LastWriteTimeChanged)
    );
    let fat_zero_mtime = SourceSnapshotAfter {
        last_write_time: 0,
        ..fat_changed_mtime
    };
    assert_eq!(
        decide_source_delete(&before_fat, &manifest_fat, &fat_zero_mtime),
        Step4Decision::KeepSource(PartialMoveReason::LastWriteTimeChanged)
    );
    let fat_ok = SourceSnapshotAfter {
        main_size: 100,
        change_time: 0,
        last_write_time: 4000,
        streams: None,
    };
    assert_eq!(
        decide_source_delete(&before_fat, &manifest_fat, &fat_ok),
        Step4Decision::DeleteSource
    );
}

#[test]
fn cross_volume_move_cancel_mid_tree_and_cleanup_only_created_copies() {
    let root = TempRoot::create("xvol-cancel");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let src_tree = src.join("tree");
    fs::create_dir_all(&src_tree).unwrap();
    fs::create_dir_all(&dst).unwrap();

    // Pre-existing file in dst must NEVER be removed by post-cancel cleanup!
    fs::write(dst.join("preexisting.txt"), b"KEEP_ME").unwrap();

    for i in 0..6 {
        fs::write(src_tree.join(format!("f{i}.txt")), format!("payload-{i}")).unwrap();
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let moved_seen = Arc::new(AtomicUsize::new(0));
    let c_hook = Arc::clone(&cancel);
    let ms_hook = Arc::clone(&moved_seen);

    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            // Cancel right as the 3rd file is about to be deleted from source (after 2 files moved).
            after_verify_before_delete: Some(Arc::new(move |_| {
                if ms_hook.fetch_add(1, Ordering::Relaxed) >= 2 {
                    c_hook.store(true, Ordering::Release);
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("tree"))],
        &wp(&dst),
        cancel,
        &opts,
        &mut cb,
        0,
    );
    assert!(rep.cancelled);
    assert_eq!(rep.succeeded, 2);

    // Every file is either: moved (only at dst, byte-identical), unmoved (intact at src, maybe
    // copied at dst on the 3rd file where cancel hit right before source delete).
    let mut moved_only_dst = 0usize;
    let mut intact_at_src = 0usize;
    for i in 0..6 {
        let name = format!("f{i}.txt");
        let expected = format!("payload-{i}").into_bytes();
        let at_src = src_tree.join(&name);
        let at_dst = dst.join("tree").join(&name);
        if at_src.exists() {
            assert_eq!(fs::read(&at_src).unwrap(), expected);
            intact_at_src += 1;
        } else {
            assert_eq!(fs::read(&at_dst).unwrap(), expected);
            moved_only_dst += 1;
        }
    }
    assert_eq!(moved_only_dst, 2);
    assert_eq!(intact_at_src, 4);

    // Clean up ONLY unmoved destination copies created by this op: preexisting.txt and moved files stay!
    let (removed, _failed) = cleanup_unmoved_destination_copies(&rep.unmoved_created_copies);
    assert!(
        removed >= 1,
        "expected unmoved 3rd file's dest copy to be cleaned"
    );
    assert_eq!(fs::read(dst.join("preexisting.txt")).unwrap(), b"KEEP_ME");
}

#[test]
fn cross_volume_move_modify_after_verify_blocked_by_share_mode() {
    let root = TempRoot::create("mod-after-verify");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let src_file = src.join("data.txt");
    fs::write(&src_file, b"ORIGINAL_DATA").unwrap();

    let append_blocked = Arc::new(AtomicBool::new(false));
    let ab_c = Arc::clone(&append_blocked);
    let sf_c = src_file.clone();

    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                let res = fs::OpenOptions::new().append(true).open(&sf_c);
                assert!(
                    res.is_err(),
                    "appending to locked move source must fail with sharing violation"
                );
                ab_c.store(true, Ordering::Release);
            })),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("data.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert!(append_blocked.load(Ordering::Acquire));
    assert!(
        rep.failed.is_empty() && rep.partial_moves.is_empty(),
        "{rep:?}"
    );
    assert_eq!(rep.succeeded, 1);
    assert!(!src_file.exists());
    assert_eq!(fs::read(dst.join("data.txt")).unwrap(), b"ORIGINAL_DATA");
}

#[test]
fn cross_volume_move_source_or_ads_held_open_for_writing_stays_at_source() {
    let root = TempRoot::create("open-write");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    // Case A: Main stream held open for writing before move starts.
    let f_main = src.join("busy_main.txt");
    fs::write(&f_main, b"v1").unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&f_main).unwrap();
    use std::io::Write;
    writer.write_all(b"-newest").unwrap();
    writer.flush().unwrap();

    // Case B: Main data unchanged, but a named ADS is held open for writing!
    let f_ads = src.join("busy_ads.txt");
    fs::write(&f_ads, b"main-stable").unwrap();
    write_ads(&f_ads, ":meta:$DATA", b"ads-v1");
    let parent_h =
        open_existing_dir_follow(&ext_cstr(&src), OpenAccess::DirHold, ShareMode::All).unwrap();
    let f_ads_h = open_relative_existing(
        &parent_h,
        &w("busy_ads.txt"),
        OpenAccess::FileRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    let ads_writer = open_relative_stream_existing(
        &f_ads_h,
        &w(":meta:$DATA"),
        OpenAccess::StreamWrite,
        ShareMode::All,
    )
    .unwrap();

    let opts = FileOpOptions {
        force_cross_volume: true,
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[
            (wp(&src), w("busy_main.txt")),
            (wp(&src), w("busy_ads.txt")),
        ],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );

    drop(writer);
    drop(ads_writer);
    drop(f_ads_h);
    drop(parent_h);

    assert_eq!(rep.succeeded, 0);
    assert_eq!(rep.skipped.len(), 2);
    assert!(
        rep.skipped
            .iter()
            .all(|s| s.reason == SkipReason::SourceBusy)
    );
    assert!(!dst.join("busy_main.txt").exists());
    assert!(!dst.join("busy_ads.txt").exists());
    assert_eq!(fs::read(&f_main).unwrap(), b"v1-newest");
    assert_eq!(fs::read(&f_ads).unwrap(), b"main-stable");
    assert_eq!(read_ads(&f_ads, ":meta:$DATA").unwrap(), b"ads-v1");
}

#[test]
fn cross_volume_move_stream_added_during_and_after_copy_keeps_source_and_reports_partial() {
    let root = TempRoot::create("stream-added");
    let src = root.path().join("src");
    let dst1 = root.path().join("dst1");
    let dst2 = root.path().join("dst2");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst1).unwrap();
    fs::create_dir(&dst2).unwrap();

    // Run 1: New named stream created on source DURING copying -> caught by manifest comparison!
    let f1 = src.join("during.txt");
    fs::write(&f1, b"MAIN_1").unwrap();
    let f1_c = f1.clone();
    let opts1 = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            during_copy_stream: Some(Arc::new(move |_| {
                write_ads(&f1_c, ":added_during:$DATA", b"NEW_STREAM_1");
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep1 = move_items(
        alloc_op_id(),
        &[(wp(&src), w("during.txt"))],
        &wp(&dst1),
        Arc::new(AtomicBool::new(false)),
        &opts1,
        &mut cb,
        0,
    );
    assert_eq!(rep1.succeeded, 0);
    assert_eq!(rep1.partial_moves.len(), 1, "{rep1:?}");
    assert!(f1.exists(), "source must be kept");
    assert_eq!(fs::read(&f1).unwrap(), b"MAIN_1");
    assert_eq!(
        read_ads(&f1, ":added_during:$DATA").unwrap(),
        b"NEW_STREAM_1"
    );
    assert_eq!(fs::read(dst1.join("during.txt")).unwrap(), b"MAIN_1");

    // Run 2: New named stream created on source AFTER verification -> caught before delete mark!
    let f2 = src.join("after.txt");
    fs::write(&f2, b"MAIN_2").unwrap();
    let f2_c = f2.clone();
    let opts2 = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                write_ads(&f2_c, ":added_after:$DATA", b"NEW_STREAM_2");
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let rep2 = move_items(
        alloc_op_id(),
        &[(wp(&src), w("after.txt"))],
        &wp(&dst2),
        Arc::new(AtomicBool::new(false)),
        &opts2,
        &mut cb,
        0,
    );
    assert_eq!(rep2.succeeded, 0);
    assert_eq!(rep2.partial_moves.len(), 1, "{rep2:?}");
    assert!(f2.exists(), "source must be kept");
    assert_eq!(fs::read(&f2).unwrap(), b"MAIN_2");
    assert_eq!(
        read_ads(&f2, ":added_after:$DATA").unwrap(),
        b"NEW_STREAM_2"
    );
    assert_eq!(fs::read(dst2.join("after.txt")).unwrap(), b"MAIN_2");
}

#[test]
fn cross_volume_move_new_file_appearing_in_source_dir_keeps_folder_and_reports_partial() {
    let root = TempRoot::create("nonempty-src");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let folder = src.join("dir");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(folder.join("first.txt"), b"one").unwrap();

    let folder_c = folder.clone();
    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                let _ = fs::write(folder_c.join("appeared_late.txt"), b"late");
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("dir"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert!(
        rep.partial_moves
            .iter()
            .any(|p| p.reason == PartialMoveReason::NonEmptySourceDir),
        "{rep:?}"
    );
    assert!(folder.exists(), "non-empty source folder must be kept");
    assert_eq!(fs::read(folder.join("appeared_late.txt")).unwrap(), b"late");
    assert_eq!(fs::read(dst.join("dir").join("first.txt")).unwrap(), b"one");
}

/// Helper test invoked as a child subprocess by `cross_volume_move_process_kill_interruption_never_loses_files`.
#[test]
fn interruption_child_worker() {
    let Ok(step) = std::env::var("QX_INTERRUPT_STEP") else {
        return; // normal test run: no-op
    };
    let src = PathBuf::from(std::env::var("QX_INTERRUPT_SRC").unwrap());
    let dst = PathBuf::from(std::env::var("QX_INTERRUPT_DST").unwrap());
    let ready = PathBuf::from(std::env::var("QX_INTERRUPT_READY").unwrap());

    let signal_and_park = move || {
        fs::write(&ready, b"READY").unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    };

    let mut hooks = FileOpTestHooks::default();
    let src_file_for_hook = src.join("victim.bin");
    match step.as_str() {
        "during_copy" => hooks.during_copy_stream = Some(Arc::new(move |_| signal_and_park())),
        "after_verify_before_rename" => {
            hooks.after_verify_before_rename = Some(Arc::new(move |_| signal_and_park()))
        }
        "after_rename_before_delete" => {
            hooks.after_verify_before_delete = Some(Arc::new(move |_| signal_and_park()))
        }
        "after_first_check_with_added_stream" => {
            hooks.after_first_check_before_final_check = Some(Arc::new(move |_| {
                write_ads(
                    &src_file_for_hook,
                    ":late_ads:$DATA",
                    b"LATE_UNCOPIED_STREAM",
                );
                signal_and_park();
            }));
        }
        "after_delete_request" => {
            hooks.after_delete_request = Some(Arc::new(move |_| signal_and_park()))
        }
        other => panic!("unknown step: {other}"),
    }

    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks,
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let _ = move_items(
        alloc_op_id(),
        &[(wp(&src), w("victim.bin"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
}

#[test]
fn cross_volume_move_process_kill_interruption_never_loses_files() {
    let exe = std::env::current_exe().unwrap();
    let main_payload = b"INTERRUPTION_TEST_PAYLOAD_0123456789_ABCDEF".to_vec();
    let ads_payload = b"ZONE_IDENTIFIER_METADATA".to_vec();

    for step in [
        "during_copy",
        "after_verify_before_rename",
        "after_rename_before_delete",
        "after_first_check_with_added_stream",
        "after_delete_request",
    ] {
        let root = TempRoot::create(&format!("kill-{step}"));
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        let ready = root.path().join("ready.flag");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();

        let src_file = src.join("victim.bin");
        fs::write(&src_file, &main_payload).unwrap();
        write_ads(&src_file, ":zone:$DATA", &ads_payload);

        let mut child = std::process::Command::new(&exe)
            .args([
                "--exact",
                "file_ops_tests::interruption_child_worker",
                "--nocapture",
            ])
            .env("QX_INTERRUPT_STEP", step)
            .env("QX_INTERRUPT_SRC", &src)
            .env("QX_INTERRUPT_DST", &dst)
            .env("QX_INTERRUPT_READY", &ready)
            .spawn()
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready.exists() && std::time::Instant::now() < deadline {
            if let Some(st) = child.try_wait().unwrap() {
                panic!("child exited early at step {step}: {st}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ready.exists(), "child never reached step {step}");

        // Abrupt OS TerminateProcess!
        child.kill().unwrap();
        let _ = child.wait();

        // Invariant (§3): for every source item, the source is intact OR the destination has a
        // verified complete copy (including all streams)!
        let dst_file = dst.join("victim.bin");
        let src_intact = src_file.exists()
            && fs::read(&src_file).ok().as_deref() == Some(main_payload.as_slice())
            && read_ads(&src_file, ":zone:$DATA").as_deref() == Some(ads_payload.as_slice());
        let dst_complete = dst_file.exists()
            && fs::read(&dst_file).ok().as_deref() == Some(main_payload.as_slice())
            && read_ads(&dst_file, ":zone:$DATA").as_deref() == Some(ads_payload.as_slice());

        assert!(
            src_intact || dst_complete,
            "DATA LOSS at step {step}: src_intact={src_intact}, dst_complete={dst_complete}"
        );
        // Earlier steps before rename must leave source strictly intact.
        if matches!(step, "during_copy" | "after_verify_before_rename") {
            assert!(src_intact, "source must stay intact when killed at {step}");
        }
        // When killed after the first check with a brand-new uncopied stream added to source,
        // source must NEVER have been marked delete-pending yet, so it and the new stream MUST
        // survive abrupt process termination!
        if step == "after_first_check_with_added_stream" {
            assert!(
                src_intact,
                "source must stay intact when killed before final confirmation"
            );
            assert_eq!(
                read_ads(&src_file, ":late_ads:$DATA").as_deref(),
                Some(b"LATE_UNCOPIED_STREAM".as_slice()),
                "late stream added after first check must survive abrupt kill"
            );
        }
        // Steps after rename must already have a complete destination copy.
        if matches!(
            step,
            "after_rename_before_delete"
                | "after_first_check_with_added_stream"
                | "after_delete_request"
        ) {
            assert!(dst_complete, "dest must be complete when killed at {step}");
        }
    }
}

// =================================================================================================
// 5. Recycle Bin accounting: unit test + real IFileOperation integration test (§3.2)
// =================================================================================================

#[test]
fn recycle_bin_accounting_unit_test_every_combination() {
    let raw = ShellRecycleResult {
        events: vec![
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\a.txt")),
                hr: 0,
                newly_created_present: true,
                newly_created_path: Some(w(r"C:\$Recycle.Bin\S-1\$R1.txt")),
            },
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\b.txt")),
                hr: 0,
                newly_created_present: true,
                newly_created_path: Some(w(r"C:\$Recycle.Bin\S-1\$R2.txt")),
            },
            // Succeeded with NULL `psiNewlyCreated` -> permanently deleted by shell (NOT restorable).
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\nuked.bin")),
                hr: 0,
                newly_created_present: false,
                newly_created_path: None,
            },
            // Failed HRESULT.
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\locked.txt")),
                hr: -2147024891, // E_ACCESSDENIED
                newly_created_present: false,
                newly_created_path: None,
            },
        ],
        parse_failures: vec![(w(r"C:\tmp\bad"), 2)],
        identity_mismatches: Vec::new(),
        replaced_after_check: Vec::new(),
        refused_not_recyclable: Vec::new(),
        uncertain: Vec::new(),
        guards_left: Vec::new(),
        aborted: true,
        overall_hr: -2144927744,
        ..Default::default()
    };

    // Shell batch had 9 items: 2 recycled, 1 nuked, 1 failed, 1 parse failure => 4 not reached.
    // Pre-check had 3 skipped, 1 permanently deleted, 0 failed.
    let acc = classify_recycle_results(9, 3, 1, 0, &raw);
    assert_eq!(acc.recycled, 2);
    assert_eq!(acc.deleted_permanently, 2); // 1 shell nuke + 1 pre-check permanent
    assert_eq!(acc.skipped, 3);
    assert_eq!(acc.failed, 2); // 1 PostDeleteItem err + 1 parse failure
    assert_eq!(acc.not_reached, 4);
    assert!(acc.aborted);

    let summary = acc.format_summary();
    assert_eq!(
        summary,
        "Cancelled. Recycle Bin: 2 (can be restored). Deleted permanently: 2. Skipped: 3. Failed: 2. Not touched: 4."
    );
}

/// Creates `name` in `dir` as a sparse file with a 2 TiB logical size (0 bytes on disk), larger
/// than any Recycle Bin. Returns false when the volume cannot make one.
fn make_oversized_sparse(dir: &Path, name: &str) -> bool {
    let Ok(dir_h) = open_existing_dir_follow(
        &ext_cstr(dir),
        OpenAccess::DirCreateWrite,
        ShareMode::ReadWrite,
    ) else {
        return false;
    };
    let Ok(fh) = create_relative_file_exclusive(
        &dir_h,
        &w(name),
        OpenAccess::FileReadWriteDelete,
        ShareMode::All,
        false,
    ) else {
        return false;
    };
    set_sparse_file_size(&fh, 2 * 1024 * 1024 * 1024 * 1024).is_ok()
}

/// Real-shell Recycle Bin batch. Rule: the shell never deletes anything permanently during a
/// Recycle Bin operation. An item too large for the bin is found in the precheck and goes through
/// the app's own non-recyclable dialog; approved, the app deletes it with its own verified
/// permanent delete, and no shell nuke dialog ever appears.
#[test]
fn recycle_bin_integration_mixed_batch_accounting_and_nuke_warning() {
    let root = TempRoot::create("recycle-int");
    let drive_root = wp(root.path()).drive_root_cstr().unwrap();

    // Ensure the test drive has Recycle Bin enabled before running the real shell integration check.
    let Ok(rb_before) = query_recycle_bin(&drive_root) else {
        return;
    };
    if !qx_win::shell_ops::can_volume_recycle(&drive_root) {
        return;
    }

    // - `rec1.txt`, `rec2.txt`: normal recyclable files -> Recycle Bin (psiNewlyCreated != NULL).
    // - `no_rb_perm.txt`: simulated Recycle-Bin-off volume -> deleted permanently by our dialog.
    // - `no_rb_skip.txt`: simulated Recycle-Bin-off volume -> skipped in our dialog.
    // - `too_big_nuke.bin`: sparse file larger than the bin -> our dialog, never the shell's.
    let rec1 = root.path().join("rec1.txt");
    let rec2 = root.path().join("rec2.txt");
    let no_rb_perm = root.path().join("no_rb_perm.txt");
    let no_rb_skip = root.path().join("no_rb_skip.txt");
    let too_big = root.path().join("too_big_nuke.bin");

    fs::write(&rec1, b"recycle-one").unwrap();
    fs::write(&rec2, b"recycle-two").unwrap();
    fs::write(&no_rb_perm, b"perm-precheck").unwrap();
    fs::write(&no_rb_skip, b"skip-precheck").unwrap();
    let created_sparse = make_oversized_sparse(root.path(), "too_big_nuke.bin");

    let no_rb_perm_wp = wp(&no_rb_perm);
    let opts_perm = FileOpOptions {
        hooks: FileOpTestHooks {
            can_recycle_override: Some(Arc::new(move |p| p != &no_rb_perm_wp)),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut batch1 = vec![
        (wp(root.path()), w("rec1.txt")),
        (wp(root.path()), w("rec2.txt")),
        (wp(root.path()), w("no_rb_perm.txt")),
    ];
    // The override answers only the volume question, so let the real size check decide here.
    let opts_perm = if created_sparse {
        batch1.push((wp(root.path()), w("too_big_nuke.bin")));
        let no_rb_perm_wp = wp(&no_rb_perm);
        let too_big_wp = wp(&too_big);
        FileOpOptions {
            hooks: FileOpTestHooks {
                can_recycle_override: Some(Arc::new(move |p| {
                    p != &no_rb_perm_wp && p != &too_big_wp
                })),
                ..Default::default()
            },
            ..Default::default()
        }
    } else {
        opts_perm
    };

    let clicker = NukeDialogAutoClicker::start().unwrap();
    let prompted = Arc::new(Mutex::new(Vec::<String>::new()));
    let prompted_c = Arc::clone(&prompted);
    let mut cb_perm = SimpleCallbacks::new(move |p| match p {
        FileOpPrompt::NonRecyclable { items } => {
            prompted_c
                .lock()
                .unwrap()
                .extend(items.iter().map(|i| String::from_utf16_lossy(i)));
            PromptReply::NonRecyclable(NonRecyclableDecision::DeletePermanently)
        }
        _ => default_prompt(p),
    });
    let rep1 = recycle_bin_delete(
        alloc_op_id(),
        &batch1,
        Arc::new(AtomicBool::new(false)),
        &opts_perm,
        &mut cb_perm,
        0,
    );
    let nuke_dialog_seen = clicker.clicked_dialog();
    drop(clicker);

    // Batch 2: no_rb_skip (simulated Recycle-Bin-off volume, user chooses SkipAll).
    let no_rb_skip_wp = wp(&no_rb_skip);
    let opts_skip = FileOpOptions {
        hooks: FileOpTestHooks {
            can_recycle_override: Some(Arc::new(move |p| p != &no_rb_skip_wp)),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb_skip = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::NonRecyclable { .. } => {
            PromptReply::NonRecyclable(NonRecyclableDecision::SkipAll)
        }
        _ => default_prompt(p),
    });
    let rep2 = recycle_bin_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("no_rb_skip.txt"))],
        Arc::new(AtomicBool::new(false)),
        &opts_skip,
        &mut cb_skip,
        0,
    );

    let acc1 = rep1.recycle.as_ref().unwrap();
    let acc2 = rep2.recycle.as_ref().unwrap();

    // Verify Recycle Bin item count increased by `acc1.recycled` BEFORE cleaning up our recycled items.
    let rb_after = query_recycle_bin(&drive_root).unwrap();
    let recycled_paths = acc1.recycled_paths.clone();

    // Always clean up ONLY our test's recycled items in `$Recycle.Bin` before assertions so even
    // a failed assertion never leaves test files in the user's Recycle Bin!
    for rp in &recycled_paths {
        cleanup_recycled_test_item(rp);
    }

    assert_eq!(acc1.recycled, 2, "expected 2 recycled items: {acc1:?}");
    assert_eq!(
        acc1.recycled_paths.len() as u64,
        acc1.recycled,
        "every recycled item must have non-NULL psiNewlyCreated"
    );
    assert_eq!(
        rb_after.num_items.saturating_sub(rb_before.num_items),
        acc1.recycled,
        "SHQueryRecycleBinW item delta must equal restorable recycled count (before={}, after={})",
        rb_before.num_items,
        rb_after.num_items
    );
    assert!(
        !nuke_dialog_seen,
        "the shell must never offer a permanent delete"
    );

    let prompted = prompted.lock().unwrap().clone();
    assert!(
        prompted.iter().any(|p| p.ends_with("no_rb_perm.txt")),
        "{prompted:?}"
    );
    let expected_perm = if created_sparse {
        assert!(
            prompted.iter().any(|p| p.ends_with("too_big_nuke.bin")),
            "an oversized file must go through our own dialog: {prompted:?}"
        );
        assert!(
            !too_big.exists(),
            "approved oversized file is deleted by the app"
        );
        2
    } else {
        1
    };
    assert_eq!(
        acc1.deleted_permanently, expected_perm,
        "permanently deleted count mismatch: {acc1:?}"
    );
    assert!(!rec1.exists() && !rec2.exists());
    assert!(!no_rb_perm.exists());
    assert!(
        !rep1.failed.iter().any(|f| f.op == "recycle_item_replaced"),
        "recycled items must be confirmed as the pinned objects: {rep1:?}"
    );

    assert_eq!(acc2.skipped, 1);
    assert_eq!(acc2.recycled, 0);
    assert_eq!(acc2.deleted_permanently, 0);
    assert!(no_rb_skip.exists(), "skipped file must stay intact!");
}

/// Round 4: an oversized file skipped in our dialog is left exactly as it was.
#[test]
fn oversized_item_skipped_in_dialog_is_preserved() {
    let root = TempRoot::create("r4-oversized-skip");
    let drive_root = wp(root.path()).drive_root_cstr().unwrap();
    if !qx_win::shell_ops::can_volume_recycle(&drive_root)
        || !make_oversized_sparse(root.path(), "big.bin")
    {
        return;
    }
    let big = root.path().join("big.bin");
    let len_before = fs::metadata(&big).unwrap().len();
    let clicker = NukeDialogAutoClicker::start().unwrap();
    let mut cb = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::NonRecyclable { .. } => {
            PromptReply::NonRecyclable(NonRecyclableDecision::SkipAll)
        }
        _ => default_prompt(p),
    });
    let rep = recycle_bin_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("big.bin"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(!clicker.clicked_dialog());
    drop(clicker);
    let acc = rep.recycle.as_ref().unwrap();
    assert_eq!(
        (acc.recycled, acc.deleted_permanently, acc.skipped),
        (0, 0, 1),
        "{rep:?}"
    );
    assert!(
        rep.skipped
            .iter()
            .any(|s| s.reason == SkipReason::NotRecyclable)
    );
    assert_eq!(
        fs::metadata(&big).unwrap().len(),
        len_before,
        "skipped file must be intact"
    );
}

/// Round 4: approving the permanent delete of a non-recyclable item is bound to the object that
/// was shown. If it is replaced while the dialog is open, the replacement is skipped, and both
/// it and the original survive.
#[test]
fn non_recyclable_approval_does_not_carry_over_to_replacement() {
    let root = TempRoot::create("r4-approval-replaced");
    let target = root.path().join("victim.txt");
    let aside = root.path().join("aside.txt");
    fs::write(&target, b"ORIGINAL").unwrap();
    let target_wp = wp(&target);
    let opts = FileOpOptions {
        hooks: FileOpTestHooks {
            can_recycle_override: Some(Arc::new(move |p| p != &target_wp)),
            ..Default::default()
        },
        ..Default::default()
    };
    let (t, a) = (target.clone(), aside.clone());
    let mut cb = SimpleCallbacks::new(move |p| match p {
        FileOpPrompt::NonRecyclable { .. } => {
            fs::rename(&t, &a).unwrap();
            fs::write(&t, b"REPLACEMENT").unwrap();
            PromptReply::NonRecyclable(NonRecyclableDecision::DeletePermanently)
        }
        _ => default_prompt(p),
    });
    let rep = recycle_bin_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("victim.txt"))],
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    let acc = rep.recycle.as_ref().unwrap();
    assert_eq!(acc.deleted_permanently, 0, "{rep:?}");
    assert!(
        rep.skipped
            .iter()
            .any(|s| s.reason == SkipReason::ParentSwappedOrIdChanged),
        "{rep:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"REPLACEMENT");
    assert_eq!(fs::read(&aside).unwrap(), b"ORIGINAL");
}

/// Round 4: when the shell itself decides at delete time to delete an item permanently instead
/// of recycling it (conditions changed after our precheck; simulated by letting oversized items
/// past it), nothing is lost. A file survives under its keep link and gets its name back; a
/// folder is protected by refusing the shell's walk of its children. Both are reported as
/// skipped and left intact, and the other items are still recycled.
#[test]
fn shell_nuke_at_delete_time_is_refused_and_reported_as_skipped() {
    let root = TempRoot::create("r4-shell-nuke-refused");
    let drive_root = wp(root.path()).drive_root_cstr().unwrap();
    if !qx_win::shell_ops::can_volume_recycle(&drive_root)
        || !make_oversized_sparse(root.path(), "big.bin")
    {
        return;
    }
    let big = root.path().join("big.bin");
    let small = root.path().join("small.txt");
    fs::write(&small, b"small").unwrap();
    let len_before = fs::metadata(&big).unwrap().len();
    let big_dir = root.path().join("bigdir");
    fs::create_dir(&big_dir).unwrap();
    fs::write(big_dir.join("note.txt"), b"keep me").unwrap();
    assert!(make_oversized_sparse(&big_dir, "inner.bin"));
    let opts = FileOpOptions {
        hooks: FileOpTestHooks {
            can_recycle_override: Some(Arc::new(|_| true)),
            ..Default::default()
        },
        ..Default::default()
    };
    let clicker = NukeDialogAutoClicker::start().unwrap();
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = recycle_bin_delete(
        alloc_op_id(),
        &[
            (wp(root.path()), w("small.txt")),
            (wp(root.path()), w("bigdir")),
            (wp(root.path()), w("big.bin")),
        ],
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    let dialog = clicker.clicked_dialog();
    drop(clicker);
    let acc = rep.recycle.clone().unwrap();
    for rp in &acc.recycled_paths {
        cleanup_recycled_test_item(rp);
    }
    assert!(!dialog, "the shell must not offer a permanent delete");
    assert_eq!(
        fs::metadata(&big).unwrap().len(),
        len_before,
        "refused item must be intact"
    );
    assert_eq!(acc.deleted_permanently, 0, "{rep:?}");
    // The shell may also delete (not recycle) a sibling in the same batch as an oversized
    // folder: then it is preserved and reported like the folder.
    if small.exists() {
        assert_eq!(acc.recycled, 0, "{rep:?}");
        assert_eq!(fs::read(&small).unwrap(), b"small");
        assert!(
            rep.skipped.iter().any(|s| s.path.ends_with("small.txt")),
            "{rep:?}"
        );
    } else {
        assert_eq!(acc.recycled, 1, "{rep:?}");
    }
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert!(
        rep.skipped
            .iter()
            .any(|s| s.reason == SkipReason::NotRecyclable && s.path.ends_with("big.bin")),
        "{rep:?}"
    );
    assert_eq!(
        fs::read(big_dir.join("note.txt")).unwrap(),
        b"keep me",
        "{rep:?}"
    );
    assert!(big_dir.join("inner.bin").exists(), "{rep:?}");
    assert!(
        rep.skipped
            .iter()
            .any(|s| s.reason == SkipReason::NotRecyclable && s.path.ends_with("bigdir")),
        "{rep:?}"
    );
    let names: Vec<String> = fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with("~qx-keep-")),
        "keep links must be gone: {names:?}"
    );
    assert!(
        !acc.aborted && !rep.cancelled,
        "a refusal is not a cancel: {rep:?}"
    );
}

// =================================================================================================
// 6. Zero handle / resource growth after many operations
// =================================================================================================

#[test]
fn repeated_file_ops_return_debug_counters_and_os_handles_to_baseline() {
    let root = TempRoot::create("churn-ops");
    let a = root.path().join("a");
    let b = root.path().join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();

    // Warm up once, then snapshot both debug counters and OS kernel handle count.
    let before = LiveCounters::snapshot();
    let os_handles_before = qx_win::metrics::current_process_handle_count().unwrap();

    let mut cb = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: true,
        }),
        _ => default_prompt(p),
    });

    for i in 0..40 {
        let name = format!("item_{i}.txt");
        let renamed = format!("item_{i}_ren.txt");
        let folder = format!("dir_{i}");
        fs::write(a.join(&name), format!("content-{i}")).unwrap();
        write_ads(&a.join(&name), ":tag:$DATA", b"meta");

        // Copy with ADS.
        let r1 = copy_items(
            alloc_op_id(),
            &[(wp(&a), w(&name))],
            &wp(&b),
            Arc::new(AtomicBool::new(false)),
            &FileOpOptions::default(),
            &mut cb,
            0,
        );
        assert_eq!(r1.succeeded, 1);

        // Cross-volume move.
        let r2 = move_items(
            alloc_op_id(),
            &[(wp(&a), w(&name))],
            &wp(&b),
            Arc::new(AtomicBool::new(false)),
            &FileOpOptions {
                force_cross_volume: true,
                ..Default::default()
            },
            &mut cb,
            0,
        );
        assert_eq!(r2.succeeded, 1);

        // Rename & new folder.
        rename_entry(&wp(&b), &w(&name), &w(&renamed)).unwrap();
        create_new_folder(&wp(&b), &w(&folder)).unwrap();

        // Permanent delete both.
        let r3 = permanent_delete(
            alloc_op_id(),
            &[(wp(&b), w(&renamed)), (wp(&b), w(&folder))],
            Arc::new(AtomicBool::new(false)),
            &FileOpOptions::default(),
            &mut cb,
            0,
        );
        assert_eq!(r3.succeeded, 2);
    }

    let after = LiveCounters::snapshot();
    assert_eq!(
        after, before,
        "debug RAII counters leaked across 40 op cycles"
    );
    let os_handles_after = qx_win::metrics::current_process_handle_count().unwrap();
    assert!(
        os_handles_after <= os_handles_before + 2,
        "OS handles grew: {os_handles_before} -> {os_handles_after}"
    );

    // Ensure enumerate_streams works cleanly on a multi-stream file too.
    let probe = a.join("probe.txt");
    fs::write(&probe, b"abc").unwrap();
    write_ads(&probe, ":s1:$DATA", b"12345");
    let ph = open_existing_dir_follow(&ext_cstr(&a), OpenAccess::DirHold, ShareMode::All).unwrap();
    let fh = open_relative_existing(
        &ph,
        &w("probe.txt"),
        OpenAccess::FileRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    let streams = enumerate_streams(&fh).unwrap();
    assert!(streams.len() >= 2);
    drop(fh);
    drop(ph);
    assert_eq!(LiveCounters::snapshot(), before);
}

// =================================================================================================
// 7. Hardening regression suite (identity binding, move barriers, ADS, shutdown)
// =================================================================================================

/// Post-cancel cleanup verifies parent ID, item ID, and unchanged content/streams;
/// replaced items, in-place modified copies, ADS-added copies, and swapped parent junctions are
/// all preserved while genuinely untouched copies are cleanly deleted.
#[test]
fn cancel_cleanup_verifies_parent_item_id_and_unchanged_content() {
    let root = TempRoot::create("b1-cleanup");
    let src = root.path().join("src");
    let dst_a = root.path().join("dst_a");
    let dst_b = root.path().join("dst_b");
    let dst_link = root.path().join("dst_link");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst_a).unwrap();
    fs::create_dir(&dst_b).unwrap();
    create_junction(&ext_cstr(&dst_link), &w(&dst_a.to_string_lossy())).unwrap();

    let mut records = Vec::new();
    let cancel_move_one = |name: &str, dst_dir: &Path| {
        fs::write(src.join(name), format!("ORIG_{name}")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c_hook = Arc::clone(&cancel);
        let opts = FileOpOptions {
            force_cross_volume: true,
            hooks: FileOpTestHooks {
                after_verify_before_delete: Some(Arc::new(move |_| {
                    c_hook.store(true, Ordering::Release);
                })),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut cb = SimpleCallbacks::new(default_prompt);
        let rep = move_items(
            alloc_op_id(),
            &[(wp(&src), w(name))],
            &wp(dst_dir),
            cancel,
            &opts,
            &mut cb,
            0,
        );
        assert!(rep.cancelled, "{rep:?}");
        assert_eq!(
            rep.unmoved_created_copies.len(),
            1,
            "expected 1 CreatedDestRecord for {name}: {rep:?}"
        );
        rep.unmoved_created_copies[0].clone()
    };

    records.push(cancel_move_one("replaced.txt", &dst_a));
    records.push(cancel_move_one("modified.txt", &dst_a));
    records.push(cancel_move_one("ads_changed.txt", &dst_a));
    records.push(cancel_move_one("swapped_parent.txt", &dst_link));
    records.push(cancel_move_one("clean.txt", &dst_a));

    // Also create a clean file WITH an original ADS so we verify closing ADS handles at cancel
    // preserves exact ChangeTime/streams and still allows clean removal!
    fs::write(src.join("clean_ads.txt"), b"ORIG_WITH_ADS").unwrap();
    write_ads(&src.join("clean_ads.txt"), ":orig:$DATA", b"ORIG_META");
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let c_hook = Arc::clone(&cancel);
        let opts = FileOpOptions {
            force_cross_volume: true,
            hooks: FileOpTestHooks {
                after_verify_before_delete: Some(Arc::new(move |_| {
                    c_hook.store(true, Ordering::Release);
                })),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut cb = SimpleCallbacks::new(default_prompt);
        let rep = move_items(
            alloc_op_id(),
            &[(wp(&src), w("clean_ads.txt"))],
            &wp(&dst_a),
            cancel,
            &opts,
            &mut cb,
            0,
        );
        assert!(rep.cancelled && rep.unmoved_created_copies.len() == 1);
        records.push(rep.unmoved_created_copies[0].clone());
    }

    // 1. Replace `replaced.txt` with a brand-new file of the exact same name and size (new File ID).
    fs::remove_file(dst_a.join("replaced.txt")).unwrap();
    fs::write(dst_a.join("replaced.txt"), b"ORIG_replaced.txt").unwrap();

    // 2. Modify `modified.txt` in place (same File ID, updated content/ChangeTime).
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(dst_a.join("modified.txt"))
            .unwrap();
        f.write_all(b"USER_EDITED_CONTENT").unwrap();
        f.sync_all().unwrap();
    }

    // 3. Add a named ADS to `ads_changed.txt` (same File ID and main bytes, changed stream list).
    write_ads(&dst_a.join("ads_changed.txt"), ":user_tag:$DATA", b"keep");

    // 4. Retarget `dst_link` to `dst_b` which has an unrelated file of the same name.
    fs::write(dst_b.join("swapped_parent.txt"), b"INNOCENT_IN_DST_B").unwrap();
    retarget_junction(&dst_link, &dst_b);

    // 5. `clean.txt` and `clean_ads.txt` stay completely untouched.
    let (removed, refused) = cleanup_unmoved_destination_copies(&records);
    assert_eq!(
        removed, 2,
        "only the genuinely untouched copies may be removed (removed={removed}, refused={refused})"
    );
    assert_eq!(refused, 4);

    assert!(
        dst_a.join("replaced.txt").exists(),
        "replaced item with new File ID must survive"
    );
    assert_eq!(
        fs::read(dst_a.join("modified.txt")).unwrap(),
        b"USER_EDITED_CONTENT",
        "in-place modified copy must survive"
    );
    assert_eq!(
        read_ads(&dst_a.join("ads_changed.txt"), ":user_tag:$DATA").as_deref(),
        Some(b"keep".as_slice()),
        "copy with added ADS must survive"
    );
    assert_eq!(
        fs::read(dst_b.join("swapped_parent.txt")).unwrap(),
        b"INNOCENT_IN_DST_B",
        "file behind retargeted parent junction must survive"
    );
    assert!(
        !dst_a.join("clean.txt").exists() && !dst_a.join("clean_ads.txt").exists(),
        "unmodified created copies (including with ADS) must be removed"
    );
}

/// A named ADS added after the first confirmation check and before
/// the final check is detected before any delete disposition is requested, keeping the source
/// intact with both streams and reporting `PartialMoveReason::StreamSetChanged`.
#[test]
fn cross_volume_move_late_stream_after_first_check_never_deletes_source() {
    let root = TempRoot::create("b2-late-ads");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    let src_file = src.join("target.txt");
    fs::write(&src_file, b"MAIN_BODY").unwrap();
    let sf_c = src_file.clone();
    let delete_requested = Arc::new(AtomicBool::new(false));
    let dr_c = Arc::clone(&delete_requested);

    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            after_first_check_before_final_check: Some(Arc::new(move |_| {
                write_ads(&sf_c, ":late:$DATA", b"MUST_NOT_BE_LOST");
            })),
            after_delete_request: Some(Arc::new(move |_| {
                dr_c.store(true, Ordering::Release);
            })),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("target.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert!(
        !delete_requested.load(Ordering::Acquire),
        "delete must never be requested when final check detects a late stream"
    );
    assert_eq!(rep.succeeded, 0);
    assert_eq!(rep.partial_moves.len(), 1, "{rep:?}");
    assert!(
        matches!(
            rep.partial_moves[0].reason,
            PartialMoveReason::StreamSetChanged | PartialMoveReason::ChangeTimeChanged
        ),
        "unexpected partial-move reason: {:?}",
        rep.partial_moves[0].reason
    );
    assert_eq!(fs::read(&src_file).unwrap(), b"MAIN_BODY");
    assert_eq!(
        read_ads(&src_file, ":late:$DATA").as_deref(),
        Some(b"MUST_NOT_BE_LOST".as_slice())
    );
}

/// Flush error fails the move and keeps source; destination main stream, ADS, and
/// rename/delete stay locked across the read-only approval dialog; adding a new ADS to the
/// destination during the dialog is detected before deleting source.
#[test]
fn cross_volume_move_flush_error_keeps_source_and_dest_pinned_across_approval() {
    let root = TempRoot::create("b3-pin-flush");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    // Part A: Injected flush error keeps source intact and cleans up temp file.
    let f_flush = src.join("flush_fail.txt");
    fs::write(&f_flush, b"KEEP_ON_FLUSH_ERROR").unwrap();
    let opts_flush = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            inject_flush_error: Some(Arc::new(|_| Some(1117))),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep_flush = move_items(
        alloc_op_id(),
        &[(wp(&src), w("flush_fail.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts_flush,
        &mut cb,
        0,
    );
    assert_eq!(rep_flush.succeeded, 0);
    assert_eq!(rep_flush.failed.len(), 1, "{rep_flush:?}");
    assert_eq!(rep_flush.failed[0].op, "flush_dest");
    assert_eq!(fs::read(&f_flush).unwrap(), b"KEEP_ON_FLUSH_ERROR");
    assert_eq!(
        fs::read_dir(&dst).unwrap().count(),
        0,
        "temp file must be deleted on flush failure"
    );

    // Part B: Destination file + ADS stay write/delete/rename-locked while read-only approval runs.
    let f_ro = src.join("ro_pinned.txt");
    fs::write(&f_ro, b"PINNED_MAIN").unwrap();
    write_ads(&f_ro, ":tag:$DATA", b"PINNED_ADS");
    set_readonly_attr(&f_ro, true);

    let dst_file_b = dst.join("ro_pinned.txt");
    let dst_rename_target = dst.join("hijacked.txt");
    let checks_ran = Arc::new(AtomicBool::new(false));
    let checks_c = Arc::clone(&checks_ran);
    let df_c = dst_file_b.clone();
    let dr_c = dst_rename_target.clone();
    let dst_dir_c = dst.clone();
    let mut cb_ro = SimpleCallbacks::new(move |p| match p {
        FileOpPrompt::ReadOnly { .. } => {
            // While approval dialog is open, destination MUST refuse write, ADS write, delete, rename.
            assert!(
                fs::OpenOptions::new().write(true).open(&df_c).is_err(),
                "destination main stream must deny write sharing across approval dialog"
            );
            let dh = open_existing_dir_follow(
                &ext_cstr(&dst_dir_c),
                OpenAccess::DirHold,
                ShareMode::All,
            )
            .unwrap();
            let fh = open_relative_existing(
                &dh,
                &w("ro_pinned.txt"),
                OpenAccess::FileRead,
                ShareMode::All,
                false,
            )
            .unwrap();
            assert!(
                open_relative_stream_existing(
                    &fh,
                    &w(":tag:$DATA"),
                    OpenAccess::StreamWrite,
                    ShareMode::All
                )
                .is_err(),
                "destination ADS must deny write sharing across approval dialog"
            );
            drop(fh);
            drop(dh);
            assert!(
                fs::remove_file(&df_c).is_err(),
                "destination must deny delete across approval dialog"
            );
            assert!(
                fs::rename(&df_c, &dr_c).is_err(),
                "destination must deny rename across approval dialog"
            );
            checks_c.store(true, Ordering::Release);
            PromptReply::ReadOnly(ReadOnlyDecision {
                clear_readonly: true,
                apply_to_all: false,
                cancel: false,
            })
        }
        _ => default_prompt(p),
    });

    let rep_ro = move_items(
        alloc_op_id(),
        &[(wp(&src), w("ro_pinned.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions {
            force_cross_volume: true,
            ..Default::default()
        },
        &mut cb_ro,
        0,
    );
    assert!(checks_ran.load(Ordering::Acquire));
    assert!(
        rep_ro.failed.is_empty() && rep_ro.partial_moves.is_empty(),
        "{rep_ro:?}"
    );
    assert_eq!(rep_ro.succeeded, 1);
    assert!(!f_ro.exists());
    assert_eq!(fs::read(&dst_file_b).unwrap(), b"PINNED_MAIN");
    assert_eq!(
        read_ads(&dst_file_b, ":tag:$DATA").as_deref(),
        Some(b"PINNED_ADS".as_slice())
    );
    // Clear read-only on moved copy so TempRoot teardown is clean.
    set_readonly_attr(&dst_file_b, false);

    // Part C: External creation of a brand-new ADS on the destination after rename and before
    // source deletion is detected by `verify_committed_dest_unchanged` (`DestinationChanged`),
    // keeping source intact!
    let f_tamper = src.join("dst_tamper.txt");
    fs::write(&f_tamper, b"TAMPER_MAIN").unwrap();
    let dst_tamper = dst.join("dst_tamper.txt");
    let dt_c = dst_tamper.clone();
    let mut cb_tamper = SimpleCallbacks::new(default_prompt);
    let rep_tamper = move_items(
        alloc_op_id(),
        &[(wp(&src), w("dst_tamper.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions {
            force_cross_volume: true,
            hooks: FileOpTestHooks {
                after_first_check_before_final_check: Some(Arc::new(move |_| {
                    write_ads(&dt_c, ":injected:$DATA", b"EXTERNAL_TAMPER");
                })),
                ..Default::default()
            },
            ..Default::default()
        },
        &mut cb_tamper,
        0,
    );
    assert_eq!(rep_tamper.succeeded, 0);
    assert_eq!(rep_tamper.partial_moves.len(), 1, "{rep_tamper:?}");
    assert_eq!(
        rep_tamper.partial_moves[0].reason,
        PartialMoveReason::DestinationChanged
    );
    assert!(
        f_tamper.exists(),
        "source must be kept when destination changed before source delete"
    );
}

/// Folder named ADS are copied, flushed, and verified in both cross-volume moves and
/// same-volume folder merges; late folder ADS keep the source folder as partial move; stream
/// enumeration errors fail both copy and move on stream-capable volumes.
#[test]
fn folder_ads_copied_verified_and_enum_error_fails_copy_and_move() {
    let root = TempRoot::create("b4-dir-ads");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    // Part A: Cross-volume move of folder with named ADS copies & verifies folder ADS.
    let dir_a = src.join("dir_ads");
    fs::create_dir(&dir_a).unwrap();
    fs::write(dir_a.join("child.txt"), b"hello").unwrap();
    write_ads(&dir_a, ":dirmeta:$DATA", b"FOLDER_STREAM_OK");

    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep_a = move_items(
        alloc_op_id(),
        &[(wp(&src), w("dir_ads"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions {
            force_cross_volume: true,
            ..Default::default()
        },
        &mut cb,
        0,
    );
    assert!(
        rep_a.failed.is_empty() && rep_a.partial_moves.is_empty(),
        "{rep_a:?}"
    );
    assert!(!dir_a.exists());
    assert_eq!(
        read_dir_ads(&dst.join("dir_ads"), ":dirmeta:$DATA").as_deref(),
        Some(b"FOLDER_STREAM_OK".as_slice())
    );
    assert_eq!(
        fs::read(dst.join("dir_ads").join("child.txt")).unwrap(),
        b"hello"
    );

    // Part B: Late named ADS added to source folder right before dir delete keeps source folder.
    let dir_b = src.join("dir_late_ads");
    fs::create_dir(&dir_b).unwrap();
    write_ads(&dir_b, ":dirmeta:$DATA", b"INITIAL_DIR_ADS");
    let db_c = dir_b.clone();
    let rep_b = move_items(
        alloc_op_id(),
        &[(wp(&src), w("dir_late_ads"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions {
            force_cross_volume: true,
            hooks: FileOpTestHooks {
                before_dir_move_delete: Some(Arc::new(move |_| {
                    write_ads(&db_c, ":late_dir:$DATA", b"ADDED_LATE");
                })),
                ..Default::default()
            },
            ..Default::default()
        },
        &mut cb,
        0,
    );
    assert!(
        rep_b
            .partial_moves
            .iter()
            .any(|p| p.reason == PartialMoveReason::StreamSetChanged),
        "{rep_b:?}"
    );
    assert!(dir_b.exists(), "source folder with late ADS must be kept");
    assert_eq!(
        read_dir_ads(&dir_b, ":late_dir:$DATA").as_deref(),
        Some(b"ADDED_LATE".as_slice())
    );

    // Part C: Same-volume folder merge copies & verifies source folder ADS onto existing dst folder.
    let dir_m_src = src.join("merge_ads");
    let dir_m_dst = dst.join("merge_ads");
    fs::create_dir(&dir_m_src).unwrap();
    fs::create_dir(&dir_m_dst).unwrap();
    fs::write(dir_m_src.join("inside.txt"), b"moved").unwrap();
    write_ads(&dir_m_src, ":merge_meta:$DATA", b"MERGED_FOLDER_ADS");

    let mut cb_ow = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: true,
        }),
        _ => default_prompt(p),
    });
    let rep_m = move_items(
        alloc_op_id(),
        &[(wp(&src), w("merge_ads"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb_ow,
        0,
    );
    assert!(
        rep_m.failed.is_empty() && rep_m.partial_moves.is_empty(),
        "{rep_m:?}"
    );
    assert!(!dir_m_src.exists());
    assert_eq!(
        read_dir_ads(&dir_m_dst, ":merge_meta:$DATA").as_deref(),
        Some(b"MERGED_FOLDER_ADS".as_slice())
    );

    // Part D: Stream-enumeration error on a stream-capable volume fails BOTH copy AND move.
    let f_enum = src.join("enum_err.txt");
    fs::write(&f_enum, b"DATA_WITH_ADS").unwrap();
    write_ads(&f_enum, ":secret:$DATA", b"MUST_NOT_DROP");
    let enum_opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            inject_stream_enum_error: Some(Arc::new(|_| Some(5))),
            ..Default::default()
        },
        ..Default::default()
    };
    let rep_copy = copy_items(
        alloc_op_id(),
        &[(wp(&src), w("enum_err.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &enum_opts,
        &mut cb,
        0,
    );
    assert_eq!(rep_copy.succeeded, 0, "copy must fail on stream-enum error");
    assert_eq!(rep_copy.failed.len(), 1, "{rep_copy:?}");
    assert!(!dst.join("enum_err.txt").exists());

    let rep_move = move_items(
        alloc_op_id(),
        &[(wp(&src), w("enum_err.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &enum_opts,
        &mut cb,
        0,
    );
    assert_eq!(rep_move.succeeded, 0, "move must fail on stream-enum error");
    assert_eq!(rep_move.failed.len(), 1, "{rep_move:?}");
    assert!(
        f_enum.exists(),
        "source must stay intact on stream-enum error"
    );
    assert!(!dst.join("enum_err.txt").exists());
}

/// Confirmed item identities block operations when a parent junction is retargeted
/// while queued; same-volume folder merge validates enumerated child IDs via already-open handles.
#[test]
fn confirmed_identity_blocks_swapped_parent_and_same_vol_merge_checks_ids() {
    let root = TempRoot::create("b5-id-bind");
    let target1 = root.path().join("target1");
    let target2 = root.path().join("target2");
    let link = root.path().join("link");
    let dst = root.path().join("dst");
    fs::create_dir(&target1).unwrap();
    fs::create_dir(&target2).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(target1.join("victim.txt"), b"TARGET_1").unwrap();
    fs::write(target2.join("victim.txt"), b"TARGET_2_PROTECTED").unwrap();
    create_junction(&ext_cstr(&link), &w(&target1.to_string_lossy())).unwrap();

    // Snapshot verified identity BEFORE confirmation/queueing (as the UI does).
    let expected = snapshot_item_identity(&wp(&link), &w("victim.txt")).unwrap();

    // Attacker retargets parent junction `link -> target2` while operation is queued/confirming.
    retarget_junction(&link, &target2);

    let mut cb = SimpleCallbacks::new(default_prompt);
    let opts = FileOpOptions {
        expected_identities: vec![Some(expected)],
        ..Default::default()
    };

    // 1. Permanent delete must refuse and leave target2\victim.txt untouched.
    let del_rep = permanent_delete(
        alloc_op_id(),
        &[(wp(&link), w("victim.txt"))],
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert_eq!(del_rep.succeeded, 0);
    assert_eq!(del_rep.skipped.len(), 1, "{del_rep:?}");
    assert_eq!(
        del_rep.skipped[0].reason,
        SkipReason::ParentSwappedOrIdChanged
    );
    assert_eq!(
        fs::read(target2.join("victim.txt")).unwrap(),
        b"TARGET_2_PROTECTED"
    );

    // 2. Copy and Move with confirmed identity must also skip cleanly.
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(&link), w("victim.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert_eq!(copy_rep.succeeded, 0);
    assert_eq!(
        copy_rep.skipped[0].reason,
        SkipReason::ParentSwappedOrIdChanged
    );
    assert!(!dst.join("victim.txt").exists());

    // 3. Verified rename must also fail without touching target2\victim.txt.
    assert!(
        rename_entry_verified(
            &wp(&link),
            &w("victim.txt"),
            &w("pwned.txt"),
            Some(expected)
        )
        .is_err()
    );
    assert_eq!(
        fs::read(target2.join("victim.txt")).unwrap(),
        b"TARGET_2_PROTECTED"
    );
    assert!(!target2.join("pwned.txt").exists());

    // Part B: Same-volume folder merge checks enumerated child File ID before moving child.
    let merge_src = root.path().join("m_src");
    let merge_dst = root.path().join("m_dst");
    let src_folder = merge_src.join("folder");
    let dst_folder = merge_dst.join("folder");
    fs::create_dir_all(&src_folder).unwrap();
    fs::create_dir_all(&dst_folder).unwrap();
    let child_path = src_folder.join("swap_me.txt");
    fs::write(&child_path, b"OLD_CHILD").unwrap();

    let child_display = wp(&child_path).display_utf16();
    let cp_c = child_path.clone();
    let swapped = Arc::new(AtomicBool::new(false));
    let sw_c = Arc::clone(&swapped);
    let merge_opts = FileOpOptions {
        hooks: FileOpTestHooks {
            before_child_open: Some(Arc::new(move |path| {
                if path == child_display && !sw_c.swap(true, Ordering::AcqRel) {
                    fs::remove_file(&cp_c).unwrap();
                    fs::write(&cp_c, b"REPLACED_CHILD").unwrap();
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb_ow = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: true,
        }),
        _ => default_prompt(p),
    });
    let merge_rep = move_items(
        alloc_op_id(),
        &[(wp(&merge_src), w("folder"))],
        &wp(&merge_dst),
        Arc::new(AtomicBool::new(false)),
        &merge_opts,
        &mut cb_ow,
        0,
    );
    assert!(swapped.load(Ordering::Acquire));
    assert!(
        merge_rep
            .skipped
            .iter()
            .any(|s| s.reason == SkipReason::ParentSwappedOrIdChanged),
        "{merge_rep:?}"
    );
    assert_eq!(
        fs::read(&child_path).unwrap(),
        b"REPLACED_CHILD",
        "replaced child must not be moved during same-volume folder merge"
    );
    assert!(!dst_folder.join("swap_me.txt").exists());
}

/// Permanent delete of a read-only folder prompts BEFORE listing or touching any
/// children, so declining or cancelling leaves both the folder and all children 100% intact.
#[test]
fn permanent_delete_readonly_folder_asks_before_touching_children() {
    let root = TempRoot::create("b6-ro-dir");
    let ro_dir = root.path().join("ro_dir");
    let sub = ro_dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(ro_dir.join("a.txt"), b"CHILD_A").unwrap();
    fs::write(sub.join("b.txt"), b"CHILD_B").unwrap();
    set_readonly_attr(&ro_dir, true);

    // 1. Decline (Skip): folder AND all children must survive untouched!
    let prompts_skip = Arc::new(AtomicUsize::new(0));
    let ps_c = Arc::clone(&prompts_skip);
    let mut cb_skip = SimpleCallbacks::new(move |p| match p {
        FileOpPrompt::ReadOnly { .. } => {
            ps_c.fetch_add(1, Ordering::Relaxed);
            PromptReply::ReadOnly(ReadOnlyDecision {
                clear_readonly: false,
                apply_to_all: false,
                cancel: false,
            })
        }
        _ => default_prompt(p),
    });
    let rep_skip = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("ro_dir"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb_skip,
        0,
    );
    assert_eq!(prompts_skip.load(Ordering::Relaxed), 1);
    assert_eq!(rep_skip.succeeded, 0);
    assert_eq!(rep_skip.skipped.len(), 1);
    assert_eq!(rep_skip.skipped[0].reason, SkipReason::ReadOnlyDeclined);
    assert_eq!(fs::read(ro_dir.join("a.txt")).unwrap(), b"CHILD_A");
    assert_eq!(fs::read(sub.join("b.txt")).unwrap(), b"CHILD_B");

    // 2. Cancel: folder AND all children must survive untouched!
    let mut cb_cancel = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::ReadOnly { .. } => PromptReply::ReadOnly(ReadOnlyDecision {
            clear_readonly: false,
            apply_to_all: false,
            cancel: true,
        }),
        _ => default_prompt(p),
    });
    let rep_cancel = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("ro_dir"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb_cancel,
        0,
    );
    assert!(rep_cancel.cancelled);
    assert_eq!(rep_cancel.succeeded, 0);
    assert_eq!(fs::read(ro_dir.join("a.txt")).unwrap(), b"CHILD_A");
    assert_eq!(fs::read(sub.join("b.txt")).unwrap(), b"CHILD_B");

    // 3. Approve (Yes): folder and all children are deleted cleanly with a single prompt.
    let prompts_yes = Arc::new(AtomicUsize::new(0));
    let py_c = Arc::clone(&prompts_yes);
    let mut cb_yes = SimpleCallbacks::new(move |p| match p {
        FileOpPrompt::ReadOnly { .. } => {
            py_c.fetch_add(1, Ordering::Relaxed);
            PromptReply::ReadOnly(ReadOnlyDecision {
                clear_readonly: true,
                apply_to_all: false,
                cancel: false,
            })
        }
        _ => default_prompt(p),
    });
    let rep_yes = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("ro_dir"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb_yes,
        0,
    );
    assert_eq!(prompts_yes.load(Ordering::Relaxed), 1);
    assert!(rep_yes.failed.is_empty(), "{rep_yes:?}");
    assert_eq!(rep_yes.succeeded, 4); // a.txt, b.txt, sub, ro_dir
    assert!(!ro_dir.exists());
}

/// Recycle Bin submission binds to verified parent + item IDs and re-verifies right
/// before calling Windows Shell; swapping a parent junction or replacing a child during
/// confirmation skips the changed item instead of recycling the wrong target.
#[test]
fn recycle_bin_swapped_parent_or_replaced_item_during_confirmation_is_skipped() {
    let root = TempRoot::create("b8-recycle-bind");
    let drive_root = wp(root.path()).drive_root_cstr().unwrap();
    if query_recycle_bin(&drive_root).is_err()
        || !qx_win::shell_ops::can_volume_recycle(&drive_root)
    {
        return;
    }

    let target1 = root.path().join("target1");
    let target2 = root.path().join("target2");
    let link = root.path().join("link");
    fs::create_dir(&target1).unwrap();
    fs::create_dir(&target2).unwrap();

    fs::write(target1.join("victim.txt"), b"T1_VICTIM").unwrap();
    fs::write(target1.join("no_rb.txt"), b"T1_NONREC").unwrap();
    fs::write(target2.join("victim.txt"), b"T2_PROTECTED").unwrap();
    create_junction(&ext_cstr(&link), &w(&target1.to_string_lossy())).unwrap();

    let id_victim = snapshot_item_identity(&wp(&link), &w("victim.txt"));
    let id_no_rb = snapshot_item_identity(&wp(&link), &w("no_rb.txt"));

    // Part A: Retarget `link -> target2` while the batch pauses at the `NonRecyclable` dialog.
    let no_rb_wp = wp(&link.join("no_rb.txt"));
    let link_c = link.clone();
    let t2_c = target2.clone();
    let mut cb = SimpleCallbacks::new(move |p| match p {
        FileOpPrompt::NonRecyclable { .. } => {
            retarget_junction(&link_c, &t2_c);
            PromptReply::NonRecyclable(NonRecyclableDecision::SkipAll)
        }
        _ => default_prompt(p),
    });
    let rep_a = recycle_bin_delete(
        alloc_op_id(),
        &[(wp(&link), w("victim.txt")), (wp(&link), w("no_rb.txt"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions {
            expected_identities: vec![id_victim, id_no_rb],
            hooks: FileOpTestHooks {
                can_recycle_override: Some(Arc::new(move |p| p != &no_rb_wp)),
                ..Default::default()
            },
            ..Default::default()
        },
        &mut cb,
        0,
    );
    if let Some(ref acc) = rep_a.recycle {
        for rp in &acc.recycled_paths {
            cleanup_recycled_test_item(rp);
        }
    }
    let acc_a = rep_a.recycle.as_ref().unwrap();
    assert_eq!(
        acc_a.recycled, 0,
        "swapped parent must not recycle: {rep_a:?}"
    );
    assert!(
        rep_a
            .skipped
            .iter()
            .any(|s| s.reason == SkipReason::ParentSwappedOrIdChanged),
        "{rep_a:?}"
    );
    assert_eq!(
        fs::read(target2.join("victim.txt")).unwrap(),
        b"T2_PROTECTED",
        "file behind retargeted junction must survive untouched"
    );
    assert_eq!(
        fs::read(target1.join("victim.txt")).unwrap(),
        b"T1_VICTIM",
        "original file must also stay untouched when parent link was retargeted"
    );

    // Part B: Same parent, one item replaced right before shell submission while sibling is valid.
    let good = target1.join("good_recycle.txt");
    let replaced = target1.join("replaced_before_shell.txt");
    fs::write(&good, b"GOOD_TO_RECYCLE").unwrap();
    fs::write(&replaced, b"OLD_VERSION").unwrap();
    let id_good = snapshot_item_identity(&wp(&target1), &w("good_recycle.txt"));
    let id_rep = snapshot_item_identity(&wp(&target1), &w("replaced_before_shell.txt"));

    let rep_path_c = replaced.clone();
    let mut cb_b = SimpleCallbacks::new(default_prompt);
    let rep_b = recycle_bin_delete(
        alloc_op_id(),
        &[
            (wp(&target1), w("good_recycle.txt")),
            (wp(&target1), w("replaced_before_shell.txt")),
        ],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions {
            expected_identities: vec![id_good, id_rep],
            hooks: FileOpTestHooks {
                before_shell_recycle: Some(Arc::new(move |_| {
                    fs::remove_file(&rep_path_c).unwrap();
                    fs::write(&rep_path_c, b"BRAND_NEW_PROTECTED").unwrap();
                })),
                ..Default::default()
            },
            ..Default::default()
        },
        &mut cb_b,
        0,
    );
    let acc_b = rep_b.recycle.as_ref().unwrap();
    let recycled_paths = acc_b.recycled_paths.clone();
    for rp in &recycled_paths {
        cleanup_recycled_test_item(rp);
    }
    assert_eq!(acc_b.recycled, 1, "valid sibling must recycle: {rep_b:?}");
    assert!(!good.exists());
    assert_eq!(
        fs::read(&replaced).unwrap(),
        b"BRAND_NEW_PROTECTED",
        "replaced item must be skipped instead of recycled"
    );
    assert!(
        rep_b
            .skipped
            .iter()
            .any(|s| s.reason == SkipReason::ParentSwappedOrIdChanged),
        "{rep_b:?}"
    );
}

/// Dropping `FileOpQueue` during a stalled operation returns within the shutdown
/// bound (detaching an uninterruptible hang), and cancels real blocking Win32 synchronous I/O via
/// `CancelSynchronousIo` so normal hung I/O unwinds and joins cleanly.
#[test]
fn file_op_queue_drop_returns_within_bound_during_stalled_op_and_cancels_sync_io() {
    let root = TempRoot::create("b7-b9-shutdown");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("stall.txt"), b"stall").unwrap();

    let before = LiveCounters::snapshot();

    // Part A: Uninterruptible stall (Condvar simulating dead SMB hang) -> drop returns bounded!
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let gate_hook = Arc::clone(&gate);
    {
        let mut q = FileOpQueue::with_shutdown_timeout(|| {}, Duration::from_millis(150));
        let opts = FileOpOptions {
            hooks: FileOpTestHooks {
                before_child_open: Some(Arc::new(move |_| {
                    let (lock, cvar) = &*gate_hook;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.0 = true; // entered
                    cvar.notify_all();
                    let _g = cvar
                        .wait_while(st, |s| !s.1)
                        .unwrap_or_else(|e| e.into_inner());
                })),
                ..Default::default()
            },
            ..Default::default()
        };
        let _ = q.submit(
            FileOpRequest::Copy {
                items: vec![(wp(&src), w("stall.txt"))],
                dst_dir: wp(&dst),
            },
            opts,
        );

        // Wait until worker is genuinely parked inside the stalled operation.
        let (lock, cvar) = &*gate;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (st, _) = cvar
            .wait_timeout_while(guard, Duration::from_secs(5), |s| !s.0)
            .unwrap_or_else(|e| e.into_inner());
        assert!(st.0, "worker never reached stalled hook");
        drop(st);

        let t0 = Instant::now();
        drop(q);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "FileOpQueue::drop hung on stalled operation ({elapsed:?})"
        );
    }

    // Release the detached worker so threads & handles return cleanly to baseline.
    {
        let (lock, cvar) = &*gate;
        lock.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        cvar.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while LiveCounters::snapshot() != before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        LiveCounters::snapshot(),
        before,
        "detached worker counters must return to baseline once unblocked"
    );

    // Part B: Real blocking Win32 `ReadFile` on a pipe -> `drop(queue)` issues `CancelSynchronousIo`
    // and joins the worker cleanly well before the timeout!
    let (read_end, _write_end) = qx_win::handle::create_blocking_pipe().unwrap();
    let entered = Arc::new(AtomicBool::new(false));
    let io_err = Arc::new(Mutex::new(None::<u32>));
    let entered_h = Arc::clone(&entered);
    let io_err_h = Arc::clone(&io_err);
    {
        let mut q = FileOpQueue::with_shutdown_timeout(|| {}, Duration::from_secs(3));
        let opts = FileOpOptions {
            hooks: FileOpTestHooks {
                before_child_open: Some(Arc::new(move |_| {
                    entered_h.store(true, Ordering::Release);
                    let err_code = read_end.read_one_byte().err().map(|e| e.code());
                    *io_err_h.lock().unwrap_or_else(|e| e.into_inner()) = err_code;
                })),
                ..Default::default()
            },
            ..Default::default()
        };
        let _ = q.submit(
            FileOpRequest::Copy {
                items: vec![(wp(&src), w("stall.txt"))],
                dst_dir: wp(&dst),
            },
            opts,
        );

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(entered.load(Ordering::Acquire));
        // Let the worker enter blocking `ReadFile` inside the kernel.
        std::thread::sleep(Duration::from_millis(25));

        let t0 = Instant::now();
        drop(q);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "CancelSynchronousIo should unblock ReadFile immediately, took {elapsed:?}"
        );
    }
    drop(_write_end);

    assert_eq!(
        *io_err.lock().unwrap_or_else(|e| e.into_inner()),
        Some(995), // ERROR_OPERATION_ABORTED
        "ReadFile must abort via CancelSynchronousIo"
    );
    assert_eq!(
        LiveCounters::snapshot(),
        before,
        "all handles and threads must return strictly to baseline"
    );
}

// =================================================================================================
// 8. Review round 2 regressions
// =================================================================================================

fn cross_volume_opts(hooks: FileOpTestHooks) -> FileOpOptions {
    FileOpOptions {
        force_cross_volume: true,
        hooks,
        ..Default::default()
    }
}

/// Blocker 1: a stream created and closed after the final pre-check is caught by the re-enumeration
/// through the delete-pending handle (source kept, mark cleared); on a clean match the mark blocks
/// any new stream and the source is deleted.
#[test]
fn cross_volume_move_delete_pending_recheck_keeps_late_stream_and_commits_clean_match() {
    let root = TempRoot::create("r2-b1-mark");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    // Part A: stream added (created and closed) right after the final pre-check.
    let late = src.join("late.txt");
    fs::write(&late, b"LATE_MAIN").unwrap();
    let late_c = late.clone();
    let deleted = Arc::new(AtomicBool::new(false));
    let deleted_c = Arc::clone(&deleted);
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("late.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &cross_volume_opts(FileOpTestHooks {
            after_final_precheck_before_delete_mark: Some(Arc::new(move |_| {
                write_ads(&late_c, ":after_final:$DATA", b"MUST_SURVIVE");
            })),
            after_delete_request: Some(Arc::new(move |_| {
                deleted_c.store(true, Ordering::Release);
            })),
            ..Default::default()
        }),
        &mut cb,
        0,
    );
    assert!(!deleted.load(Ordering::Acquire), "{rep:?}");
    assert_eq!(rep.succeeded, 0, "{rep:?}");
    assert_eq!(rep.partial_moves.len(), 1, "{rep:?}");
    assert!(
        matches!(
            rep.partial_moves[0].reason,
            PartialMoveReason::StreamSetChanged | PartialMoveReason::ChangeTimeChanged
        ),
        "{rep:?}"
    );
    // The delete mark was cleared: the source is still readable by name, with both streams.
    assert_eq!(fs::read(&late).unwrap(), b"LATE_MAIN");
    assert_eq!(
        read_ads(&late, ":after_final:$DATA").as_deref(),
        Some(b"MUST_SURVIVE".as_slice())
    );

    // Part B: clean match; a stream creation attempted while marked fails, then the source goes.
    let clean = src.join("clean.txt");
    fs::write(&clean, b"CLEAN_MAIN").unwrap();
    write_ads(&clean, ":orig:$DATA", b"ORIG_ADS");
    let clean_c = clean.clone();
    let blocked = Arc::new(AtomicBool::new(false));
    let blocked_c = Arc::clone(&blocked);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("clean.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &cross_volume_opts(FileOpTestHooks {
            after_delete_mark_before_recheck: Some(Arc::new(move |_| {
                let mut p = clean_c.as_os_str().to_os_string();
                p.push(":while_marked:$DATA");
                blocked_c.store(
                    fs::write(PathBuf::from(p), b"X").is_err(),
                    Ordering::Release,
                );
            })),
            ..Default::default()
        }),
        &mut cb,
        0,
    );
    assert!(
        blocked.load(Ordering::Acquire),
        "delete-pending must block new streams"
    );
    assert_eq!(rep.succeeded, 1, "{rep:?}");
    assert!(rep.partial_moves.is_empty(), "{rep:?}");
    assert!(!clean.exists());
    let moved = dst.join("clean.txt");
    assert_eq!(fs::read(&moved).unwrap(), b"CLEAN_MAIN");
    assert_eq!(
        read_ads(&moved, ":orig:$DATA").as_deref(),
        Some(b"ORIG_ADS".as_slice())
    );
}

/// Blocker 2: merging a folder never truncates a same-named stream already on the destination
/// folder; the collision is reported (partial move, or skipped on copy) and the source is kept.
#[test]
fn folder_merge_keeps_existing_destination_folder_stream() {
    let root = TempRoot::create("r2-b2-dir-stream");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let mut cb_ow = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: true,
        }),
        _ => default_prompt(p),
    });

    for (name, cross_volume, is_move) in [
        ("same_vol_move", false, true),
        ("cross_vol_move", true, true),
        ("copy", false, false),
    ] {
        let s = src.join(name);
        let d = dst.join(name);
        fs::create_dir(&s).unwrap();
        fs::create_dir(&d).unwrap();
        write_ads(&s, ":tag:$DATA", b"NEW_SOURCE_VALUE");
        write_ads(&d, ":tag:$DATA", b"OLD");
        let opts = FileOpOptions {
            force_cross_volume: cross_volume,
            ..Default::default()
        };
        let items = [(wp(&src), w(name))];
        let rep = if is_move {
            move_items(
                alloc_op_id(),
                &items,
                &wp(&dst),
                Arc::new(AtomicBool::new(false)),
                &opts,
                &mut cb_ow,
                0,
            )
        } else {
            copy_items(
                alloc_op_id(),
                &items,
                &wp(&dst),
                Arc::new(AtomicBool::new(false)),
                &opts,
                &mut cb_ow,
                0,
            )
        };
        assert_eq!(
            read_dir_ads(&d, ":tag:$DATA").as_deref(),
            Some(b"OLD".as_slice()),
            "{name}: existing destination folder stream must be untouched: {rep:?}"
        );
        assert_eq!(
            read_dir_ads(&s, ":tag:$DATA").as_deref(),
            Some(b"NEW_SOURCE_VALUE".as_slice()),
            "{name}: source folder and its stream must be kept: {rep:?}"
        );
        if is_move {
            assert!(
                rep.partial_moves
                    .iter()
                    .any(|p| p.reason == PartialMoveReason::StreamCollision),
                "{name}: {rep:?}"
            );
        } else {
            assert!(
                rep.skipped
                    .iter()
                    .any(|s| s.reason == SkipReason::ReplaceNotSupported),
                "{name}: {rep:?}"
            );
        }
    }
}

/// Cancels a cross-volume folder move right after its first file is verified, returning the
/// records of the copies it created (the file and the folder).
fn cancelled_folder_move_records(src: &Path, name: &str, dst: &Path) -> Vec<CreatedDestRecord> {
    let cancel = Arc::new(AtomicBool::new(false));
    let c_hook = Arc::clone(&cancel);
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(src), w(name))],
        &wp(dst),
        cancel,
        &cross_volume_opts(FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                c_hook.store(true, Ordering::Release);
            })),
            ..Default::default()
        }),
        &mut cb,
        0,
    );
    assert!(rep.cancelled, "{rep:?}");
    assert_eq!(rep.unmoved_created_copies.len(), 2, "{rep:?}");
    rep.unmoved_created_copies
}

/// Blockers 3, 8 and 9: "Remove copies" keeps a folder whose stream was edited in place with the
/// same length (verified by content hash, not name and length), and stops when cancelled.
#[test]
fn cleanup_keeps_folder_with_same_length_stream_edit_and_honours_cancel() {
    let root = TempRoot::create("r2-b3-cleanup");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    for name in ["edited", "clean"] {
        let d = src.join(name);
        fs::create_dir(&d).unwrap();
        fs::write(d.join("child.txt"), b"child").unwrap();
        write_ads(&d, ":tag:$DATA", b"AAAA");
    }
    let mut records = cancelled_folder_move_records(&src, "edited", &dst);
    records.extend(cancelled_folder_move_records(&src, "clean", &dst));

    // Same-length edit of the copied folder's stream. Removing the child (done by cleanup itself)
    // changes the folder's times anyway, so only the content hash can catch this.
    write_ads(&dst.join("edited"), ":tag:$DATA", b"BBBB");

    // Cancelled before it starts: nothing is touched and the result says so.
    let (removed, refused, cancelled) =
        cleanup_unmoved_destination_copies_cancellable(&records, &AtomicBool::new(true));
    assert_eq!((removed, refused, cancelled), (0, 0, true));
    assert!(dst.join("clean").join("child.txt").exists());

    let (removed, refused) = cleanup_unmoved_destination_copies(&records);
    assert_eq!((removed, refused), (3, 1), "{records:?}");
    assert!(!dst.join("clean").exists());
    assert_eq!(
        read_dir_ads(&dst.join("edited"), ":tag:$DATA").as_deref(),
        Some(b"BBBB".as_slice()),
        "folder with an edited stream must be kept"
    );
}

/// Blocker 4: when identities are required, an item without one is skipped, never matched.
#[test]
fn missing_identity_is_skipped_never_treated_as_match() {
    let root = TempRoot::create("r2-b4-no-id");
    let dir = root.path().join("dir");
    let dst = root.path().join("dst");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(dir.join("victim.txt"), b"KEEP").unwrap();
    let opts = FileOpOptions {
        expected_identities: vec![None],
        require_identities: true,
        ..Default::default()
    };
    let items = [(wp(&dir), w("victim.txt"))];
    let mut cb = SimpleCallbacks::new(default_prompt);

    let del = permanent_delete(
        alloc_op_id(),
        &items,
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    let mv = move_items(
        alloc_op_id(),
        &items,
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    let rec = recycle_bin_delete(
        alloc_op_id(),
        &items,
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    for rep in [&del, &mv, &rec] {
        assert_eq!(rep.succeeded, 0, "{rep:?}");
        assert_eq!(rep.skipped.len(), 1, "{rep:?}");
        assert_eq!(rep.skipped[0].reason, SkipReason::IdentityUnavailable);
    }
    assert_eq!(fs::read(dir.join("victim.txt")).unwrap(), b"KEEP");
    assert!(!dst.join("victim.txt").exists());
}

/// Blocker 5: an item swapped for another object after verification is never recycled in its
/// place: the pinned handle follows the verified object, so the swap is detected and skipped.
#[test]
fn recycle_bin_item_replaced_after_verification_is_skipped() {
    let root = TempRoot::create("r2-b5-recycle-pin");
    let drive_root = wp(root.path()).drive_root_cstr().unwrap();
    if query_recycle_bin(&drive_root).is_err()
        || !qx_win::shell_ops::can_volume_recycle(&drive_root)
    {
        return;
    }
    let item = root.path().join("pinned.txt");
    let aside = root.path().join("aside.txt");
    fs::write(&item, b"VERIFIED_ORIGINAL").unwrap();
    let id = snapshot_item_identity(&wp(root.path()), &w("pinned.txt"));
    let (item_c, aside_c) = (item.clone(), aside.clone());
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = recycle_bin_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("pinned.txt"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions {
            expected_identities: vec![id],
            require_identities: true,
            hooks: FileOpTestHooks {
                after_recycle_verify_before_shell_parse: Some(Arc::new(move |_| {
                    // The pin denies writes, but the object may be moved; swap another in.
                    assert!(
                        fs::OpenOptions::new().write(true).open(&item_c).is_err(),
                        "pinned item must not be writable"
                    );
                    fs::rename(&item_c, &aside_c).unwrap();
                    fs::write(&item_c, b"REPLACEMENT_MUST_SURVIVE").unwrap();
                })),
                ..Default::default()
            },
            ..Default::default()
        },
        &mut cb,
        0,
    );
    let acc = rep.recycle.as_ref().unwrap();
    for rp in &acc.recycled_paths {
        cleanup_recycled_test_item(rp);
    }
    assert_eq!(acc.recycled, 0, "{rep:?}");
    assert_eq!(fs::read(&item).unwrap(), b"REPLACEMENT_MUST_SURVIVE");
    assert_eq!(fs::read(&aside).unwrap(), b"VERIFIED_ORIGINAL");
    assert!(
        rep.skipped
            .iter()
            .any(|s| s.reason == SkipReason::ParentSwappedOrIdChanged),
        "{rep:?}"
    );
}

/// Blocker 6: a permanent delete stalled while the queue closes resumes on its detached worker and
/// must not delete anything after cancellation.
#[test]
fn stalled_permanent_delete_never_resumes_after_queue_close() {
    let root = TempRoot::create("r2-b6-detached");
    let victim = root.path().join("keep.txt");
    fs::write(&victim, b"KEEP").unwrap();
    let before = LiveCounters::snapshot();

    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let gate_hook = Arc::clone(&gate);
    {
        let mut q = FileOpQueue::with_shutdown_timeout(|| {}, Duration::from_millis(150));
        let opts = FileOpOptions {
            hooks: FileOpTestHooks {
                before_child_open: Some(Arc::new(move |_| {
                    let (lock, cvar) = &*gate_hook;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.0 = true;
                    cvar.notify_all();
                    let _g = cvar
                        .wait_while(st, |s| !s.1)
                        .unwrap_or_else(|e| e.into_inner());
                })),
                ..Default::default()
            },
            ..Default::default()
        };
        let _ = q.submit(
            FileOpRequest::PermanentDelete {
                items: vec![(wp(root.path()), w("keep.txt"))],
            },
            opts,
        );
        let (lock, cvar) = &*gate;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (st, _) = cvar
            .wait_timeout_while(guard, Duration::from_secs(5), |s| !s.0)
            .unwrap_or_else(|e| e.into_inner());
        assert!(st.0, "worker never reached the stalled hook");
        drop(st);
        drop(q); // close: cancels and detaches the stalled worker
    }
    {
        let (lock, cvar) = &*gate;
        lock.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        cvar.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while LiveCounters::snapshot() != before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(LiveCounters::snapshot(), before);
    assert_eq!(fs::read(&victim).unwrap(), b"KEEP");
}

/// Blocker 10: a moved link's destination stays held across the read-only approval dialog (it
/// cannot be deleted or replaced), and without the symlink privilege the item is skipped instead
/// of adopting a link reopened by name. The junction half runs everywhere; the symlink half needs
/// Developer Mode or elevation (CI).
#[test]
fn link_move_holds_destination_and_symlink_skips_without_privilege() {
    let root = TempRoot::create("r2-b10-links");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let target_dir = root.path().join("target_dir");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::create_dir(&target_dir).unwrap();
    fs::write(root.path().join("target.txt"), b"TARGET").unwrap();

    // Try to delete the committed destination link while the read-only approval dialog is open.
    // The destination of the move in progress (earlier, finished moves are no longer held).
    let current = Arc::new(Mutex::new(PathBuf::new()));
    let current_c = Arc::clone(&current);
    let dst_removed = Arc::new(AtomicBool::new(false));
    let dr_c = Arc::clone(&dst_removed);
    let mut cb_ro = SimpleCallbacks::new(move |p| match p {
        FileOpPrompt::ReadOnly { .. } => {
            let cur = current_c.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if fs::remove_dir(&cur).is_ok() || fs::remove_file(&cur).is_ok() {
                dr_c.store(true, Ordering::Release);
            }
            PromptReply::ReadOnly(ReadOnlyDecision {
                clear_readonly: true,
                apply_to_all: false,
                cancel: false,
            })
        }
        _ => default_prompt(p),
    });
    let mut move_one = |name: &str, hooks: FileOpTestHooks| {
        *current.lock().unwrap_or_else(|e| e.into_inner()) = dst.join(name);
        move_items(
            alloc_op_id(),
            &[(wp(&src), w(name))],
            &wp(&dst),
            Arc::new(AtomicBool::new(false)),
            &cross_volume_opts(hooks),
            &mut cb_ro,
            0,
        )
    };

    // Part A: read-only junction.
    create_junction(
        &ext_cstr(&src.join("junc")),
        &w(&target_dir.to_string_lossy()),
    )
    .unwrap();
    set_readonly_attr(&src.join("junc"), true);
    let rep = move_one("junc", FileOpTestHooks::default());
    assert!(!dst_removed.load(Ordering::Acquire), "{rep:?}");
    assert_eq!(rep.succeeded, 1, "{rep:?}");
    assert!(fs::symlink_metadata(dst.join("junc")).is_ok());
    assert!(fs::symlink_metadata(src.join("junc")).is_err());
    assert!(target_dir.exists());

    let target = WideCString::new(&root.path().join("target.txt").to_string_lossy()).unwrap();
    for name in ["held", "denied"] {
        if create_symlink(&ext_cstr(&src.join(name)), &target, false).is_err() {
            // Symlink creation requires Developer Mode or elevation; skip gracefully if unavailable.
            return;
        }
    }

    // Part B: read-only symlink.
    set_readonly_attr(&src.join("held"), true);
    let rep = move_one("held", FileOpTestHooks::default());
    assert!(!dst_removed.load(Ordering::Acquire), "{rep:?}");
    assert_eq!(rep.succeeded, 1, "{rep:?}");
    assert!(fs::symlink_metadata(dst.join("held")).is_ok());
    assert!(fs::symlink_metadata(src.join("held")).is_err());

    // Part C: symlink privilege missing -> skipped, source kept, nothing new in the destination.
    let rep = move_one(
        "denied",
        FileOpTestHooks {
            inject_symlink_privilege_denied: Some(Arc::new(|_| Some(1314))),
            ..Default::default()
        },
    );
    assert_eq!(rep.succeeded, 0, "{rep:?}");
    assert!(
        rep.skipped
            .iter()
            .any(|s| s.reason == SkipReason::SymlinkPrivilegeDenied),
        "{rep:?}"
    );
    assert!(fs::symlink_metadata(src.join("denied")).is_ok());
    let mut left: Vec<_> = fs::read_dir(&dst)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, vec!["held", "junc"]);
}

/// Known-answer vector for the CNG content hash that "Remove copies" relies on (FIPS 180-2).
#[test]
fn sha256_known_answer() {
    let hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
    assert_eq!(
        hex(crate::file_ops::sha256_bytes(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

// =================================================================================================
// 9. Review round 3 regressions
// =================================================================================================

fn path_ends_with(p: &[u16], leaf: &str) -> bool {
    String::from_utf16_lossy(p).ends_with(leaf)
}

fn overwrite_prompt(p: FileOpPrompt) -> PromptReply {
    match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: true,
        }),
        _ => default_prompt(p),
    }
}

/// Blocker 1 (and 4/7 for folders): when the source delete mark cannot be cleared, the source may
/// still disappear, so the destination is reported as uncertain and never offered for cleanup.
#[test]
fn clear_mark_failure_never_offers_destination_for_cleanup() {
    let root = TempRoot::create("r3-b1-clear-fail");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("file.txt"), b"ONLY_COPY").unwrap();
    let fold = src.join("fold");
    fs::create_dir(&fold).unwrap();
    fs::write(fold.join("child.txt"), b"CHILD").unwrap();

    for (name, leaf) in [("file.txt", "\\file.txt"), ("fold", "\\fold")] {
        let cancel = Arc::new(AtomicBool::new(false));
        let c_hook = Arc::clone(&cancel);
        let mut cb = SimpleCallbacks::new(default_prompt);
        let rep = move_items(
            alloc_op_id(),
            &[(wp(&src), w(name))],
            &wp(&dst),
            cancel,
            &cross_volume_opts(FileOpTestHooks {
                // Cancel while marked (forces the rollback), and make the clear fail.
                after_delete_mark_before_recheck: Some(Arc::new(move |p| {
                    if path_ends_with(p, leaf) {
                        c_hook.store(true, Ordering::Release);
                    }
                })),
                inject_clear_mark_error: Some(Arc::new(move |p| {
                    path_ends_with(p, leaf).then_some(5)
                })),
                ..Default::default()
            }),
            &mut cb,
            0,
        );
        assert!(
            rep.partial_moves
                .iter()
                .any(|p| p.reason == PartialMoveReason::ClearDeleteMarkFailed(5)),
            "{name}: {rep:?}"
        );
        assert!(
            rep.failed.iter().any(|f| f.op == "clear_delete_pending"),
            "{name}: {rep:?}"
        );
        assert!(
            !rep.unmoved_created_copies
                .iter()
                .any(|r| r.leaf_name == w(name)),
            "{name}: destination must never be offered for cleanup: {rep:?}"
        );
        assert!(dst.join(name).exists(), "{name}: destination must be kept");
    }
    assert_eq!(fs::read(dst.join("file.txt")).unwrap(), b"ONLY_COPY");
    assert_eq!(
        fs::read(dst.join("fold").join("child.txt")).unwrap(),
        b"CHILD"
    );
}

/// Blocker 2: a stream added to a recorded copy after cleanup's first check is caught by the
/// re-enumeration through the delete-pending handle; the copy and its new stream are kept.
#[test]
fn cleanup_keeps_copy_when_stream_added_after_first_check() {
    let root = TempRoot::create("r3-b2-cleanup-late");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("copy.txt"), b"BODY").unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let c_hook = Arc::clone(&cancel);
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("copy.txt"))],
        &wp(&dst),
        cancel,
        &cross_volume_opts(FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                c_hook.store(true, Ordering::Release);
            })),
            ..Default::default()
        }),
        &mut cb,
        0,
    );
    assert_eq!(rep.unmoved_created_copies.len(), 1, "{rep:?}");
    let copy = dst.join("copy.txt");
    let copy_c = copy.clone();
    let out = crate::file_ops::cleanup_with_hook(
        &rep.unmoved_created_copies,
        &AtomicBool::new(false),
        &move |_| write_ads(&copy_c, ":late:$DATA", b"USER_DATA"),
        None,
    );
    assert_eq!((out.removed, out.failed, out.cancelled), (0, 1, false));
    assert!(out.uncertain.is_empty(), "{out:?}");
    assert_eq!(fs::read(&copy).unwrap(), b"BODY");
    assert_eq!(
        read_ads(&copy, ":late:$DATA").as_deref(),
        Some(b"USER_DATA".as_slice())
    );
}

/// Round 4, item 2: cleanup refuses a copy that gained a stream, and clearing its delete mark
/// fails. A single failure is retried; a lasting one means the copy may go when the handle
/// closes, so it is reported as uncertain with its path, never silently counted as kept.
#[test]
fn cleanup_clear_mark_failure_is_reported_as_uncertain() {
    for fail_times in [1u32, u32::MAX] {
        let root = TempRoot::create("r4-cleanup-clear-fail");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("copy.txt"), b"BODY").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c_hook = Arc::clone(&cancel);
        let mut cb = SimpleCallbacks::new(default_prompt);
        let rep = move_items(
            alloc_op_id(),
            &[(wp(&src), w("copy.txt"))],
            &wp(&dst),
            cancel,
            &cross_volume_opts(FileOpTestHooks {
                after_verify_before_delete: Some(Arc::new(move |_| {
                    c_hook.store(true, Ordering::Release);
                })),
                ..Default::default()
            }),
            &mut cb,
            0,
        );
        assert_eq!(rep.unmoved_created_copies.len(), 1, "{rep:?}");
        let copy = dst.join("copy.txt");
        let copy_c = copy.clone();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let inject = |p: &[u16]| {
            (path_ends_with(p, "copy.txt") && calls.fetch_add(1, Ordering::AcqRel) < fail_times)
                .then_some(5)
        };
        let out = crate::file_ops::cleanup_with_hook(
            &rep.unmoved_created_copies,
            &AtomicBool::new(false),
            &move |_| write_ads(&copy_c, ":late:$DATA", b"USER_DATA"),
            Some(&inject),
        );
        assert_eq!((out.removed, out.failed, out.cancelled), (0, 1, false));
        if fail_times == 1 {
            // The retry cleared the mark: the copy and its new stream are kept.
            assert!(out.uncertain.is_empty(), "{out:?}");
            assert_eq!(fs::read(&copy).unwrap(), b"BODY");
            assert_eq!(
                read_ads(&copy, ":late:$DATA").as_deref(),
                Some(b"USER_DATA".as_slice())
            );
        } else {
            assert_eq!(out.uncertain.len(), 1, "{out:?}");
            assert!(out.uncertain[0].ends_with("copy.txt"), "{out:?}");
        }
    }
}

/// Blocker 3: a folder whose stream capability is Unknown is never removed after a move (same
/// volume merge or cross-volume); it is kept and reported as a partial move.
#[test]
fn folder_move_with_unknown_stream_support_keeps_source() {
    let root = TempRoot::create("r3-b3-unknown");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let mut cb = SimpleCallbacks::new(overwrite_prompt);
    for (name, cross_volume) in [("merge", false), ("cross", true)] {
        fs::create_dir(src.join(name)).unwrap();
        fs::write(src.join(name).join("c.txt"), b"c").unwrap();
        if !cross_volume {
            fs::create_dir(dst.join(name)).unwrap();
        }
        let rep = move_items(
            alloc_op_id(),
            &[(wp(&src), w(name))],
            &wp(&dst),
            Arc::new(AtomicBool::new(false)),
            &FileOpOptions {
                force_cross_volume: cross_volume,
                hooks: FileOpTestHooks {
                    source_dir_stream_support: Some(VolumeStreamSupport::Unknown),
                    ..Default::default()
                },
                ..Default::default()
            },
            &mut cb,
            0,
        );
        assert!(src.join(name).exists(), "{name}: {rep:?}");
        assert!(
            rep.partial_moves
                .iter()
                .any(|p| p.reason == PartialMoveReason::StreamListUnavailable),
            "{name}: {rep:?}"
        );
    }
}

/// Blocker 4 (and 7): cancellation that arrives during the blocking post-mark re-check is seen
/// before the commit; the source is kept. In a same-volume merge a failed clear is reported.
#[test]
fn cancel_during_post_mark_recheck_keeps_source() {
    let root = TempRoot::create("r3-b4-late-cancel");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("f.txt"), b"KEEP_ME").unwrap();
    fs::create_dir(src.join("m1")).unwrap();
    fs::create_dir(dst.join("m1")).unwrap();
    fs::create_dir(src.join("m2")).unwrap();
    fs::create_dir(dst.join("m2")).unwrap();

    // Cancel inside the post-mark stream enumeration (after the pre-query cancel sample).
    let run_move = |name: &str, cross_volume: bool, clear_error: Option<u32>| {
        let cancel = Arc::new(AtomicBool::new(false));
        let marked = Arc::new(AtomicBool::new(false));
        let (c_hook, m_hook, m_enum) = (
            Arc::clone(&cancel),
            Arc::clone(&marked),
            Arc::clone(&marked),
        );
        let mut cb = SimpleCallbacks::new(overwrite_prompt);
        move_items(
            alloc_op_id(),
            &[(wp(&src), w(name))],
            &wp(&dst),
            cancel,
            &FileOpOptions {
                force_cross_volume: cross_volume,
                hooks: FileOpTestHooks {
                    after_delete_mark_before_recheck: Some(Arc::new(move |_| {
                        m_hook.store(true, Ordering::Release);
                    })),
                    inject_stream_enum_error: Some(Arc::new(move |_| {
                        if m_enum.load(Ordering::Acquire) {
                            c_hook.store(true, Ordering::Release);
                        }
                        None
                    })),
                    inject_clear_mark_error: Some(Arc::new(move |_| clear_error)),
                    ..Default::default()
                },
                ..Default::default()
            },
            &mut cb,
            0,
        )
    };

    let rep = run_move("f.txt", true, None);
    assert!(rep.cancelled, "{rep:?}");
    assert_eq!(fs::read(src.join("f.txt")).unwrap(), b"KEEP_ME");
    assert_eq!(rep.unmoved_created_copies.len(), 1, "{rep:?}");

    let rep = run_move("m1", false, None);
    assert!(rep.cancelled, "{rep:?}");
    assert!(src.join("m1").exists(), "{rep:?}");

    let rep = run_move("m2", false, Some(5));
    assert!(
        rep.partial_moves
            .iter()
            .any(|p| p.reason == PartialMoveReason::ClearDeleteMarkFailed(5)),
        "merge must report a failed clear: {rep:?}"
    );
}

/// Blocker 6: cancellation during a link move's final destination check keeps the source link.
#[test]
fn junction_move_cancelled_after_destination_check_keeps_source() {
    let root = TempRoot::create("r3-b6-link-cancel");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let target = root.path().join("target");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::create_dir(&target).unwrap();
    create_junction(&ext_cstr(&src.join("j")), &w(&target.to_string_lossy())).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let c_hook = Arc::clone(&cancel);
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("j"))],
        &wp(&dst),
        cancel,
        &cross_volume_opts(FileOpTestHooks {
            after_link_dest_check: Some(Arc::new(move |_| {
                c_hook.store(true, Ordering::Release);
            })),
            ..Default::default()
        }),
        &mut cb,
        0,
    );
    assert!(rep.cancelled, "{rep:?}");
    assert_eq!(rep.succeeded, 0, "{rep:?}");
    assert!(fs::symlink_metadata(src.join("j")).is_ok());
}

/// Round 5, item 4: a childless folder that holds a named stream is never handed to the shell
/// (which would delete it as one item if it decided not to recycle it). It goes to our
/// non-recyclable dialog; skipped or cancelled, it stays with its stream.
#[test]
fn folder_with_named_stream_needs_consent_before_any_delete() {
    let root = TempRoot::create("r5-dir-stream");
    let dir = root.path().join("tagged");
    fs::create_dir(&dir).unwrap();
    write_ads(&dir, ":tag:$DATA", b"FOLDER_DATA");
    // The volume check alone would send it to the shell.
    let opts = FileOpOptions {
        hooks: FileOpTestHooks {
            can_recycle_override: Some(Arc::new(|_| true)),
            ..Default::default()
        },
        ..Default::default()
    };
    for decision in [
        NonRecyclableDecision::SkipAll,
        NonRecyclableDecision::Cancel,
    ] {
        let prompted = Arc::new(Mutex::new(Vec::<String>::new()));
        let prompted_c = Arc::clone(&prompted);
        let mut cb = SimpleCallbacks::new(move |p| match p {
            FileOpPrompt::NonRecyclable { items } => {
                prompted_c
                    .lock()
                    .unwrap()
                    .extend(items.iter().map(|i| String::from_utf16_lossy(i)));
                PromptReply::NonRecyclable(decision)
            }
            _ => default_prompt(p),
        });
        let rep = recycle_bin_delete(
            alloc_op_id(),
            &[(wp(root.path()), w("tagged"))],
            Arc::new(AtomicBool::new(false)),
            &opts,
            &mut cb,
            0,
        );
        let acc = rep.recycle.as_ref().unwrap();
        assert!(
            prompted
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ends_with("tagged")),
            "{rep:?}"
        );
        assert_eq!((acc.recycled, acc.deleted_permanently), (0, 0), "{rep:?}");
        assert_eq!(
            read_dir_ads(&dir, ":tag:$DATA").as_deref(),
            Some(b"FOLDER_DATA".as_slice())
        );
    }
}

/// Round 6, item 1: a folder that had no named stream at the pre-check gains one while the
/// non-recyclable dialog (for another item) is open. The streams are checked again on the held
/// handle right before the shell handoff, so the folder goes to the user's consent, not to the
/// shell; skipped or cancelled, it stays with its stream.
#[test]
fn folder_stream_added_during_dialog_needs_consent() {
    for decision in [
        NonRecyclableDecision::SkipAll,
        NonRecyclableDecision::Cancel,
    ] {
        let root = TempRoot::create("r6-dir-stream-late");
        let dir = root.path().join("tagged");
        fs::create_dir(&dir).unwrap();
        fs::write(root.path().join("other.txt"), b"OTHER").unwrap();
        let other_wp = wp(&root.path().join("other.txt"));
        let opts = FileOpOptions {
            hooks: FileOpTestHooks {
                can_recycle_override: Some(Arc::new(move |p| p != &other_wp)),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompts = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let (prompts_c, dir_c) = (Arc::clone(&prompts), dir.clone());
        let mut cb = SimpleCallbacks::new(move |p| match p {
            FileOpPrompt::NonRecyclable { items } => {
                let mut seen = prompts_c.lock().unwrap();
                if seen.is_empty() {
                    write_ads(&dir_c, ":tag:$DATA", b"LATE_DATA");
                }
                seen.push(items.iter().map(|i| String::from_utf16_lossy(i)).collect());
                PromptReply::NonRecyclable(if seen.len() == 1 {
                    NonRecyclableDecision::SkipAll
                } else {
                    decision
                })
            }
            _ => default_prompt(p),
        });
        let rep = recycle_bin_delete(
            alloc_op_id(),
            &[
                (wp(root.path()), w("other.txt")),
                (wp(root.path()), w("tagged")),
            ],
            Arc::new(AtomicBool::new(false)),
            &opts,
            &mut cb,
            0,
        );
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2, "{rep:?}");
        assert!(
            prompts[0].iter().all(|p| !p.ends_with("tagged")),
            "{prompts:?}"
        );
        assert!(
            prompts[1].iter().any(|p| p.ends_with("tagged")),
            "{prompts:?}"
        );
        let acc = rep.recycle.as_ref().unwrap();
        assert_eq!((acc.recycled, acc.deleted_permanently), (0, 0), "{rep:?}");
        assert_eq!(
            read_dir_ads(&dir, ":tag:$DATA").as_deref(),
            Some(b"LATE_DATA".as_slice())
        );
        assert!(root.path().join("other.txt").exists());
    }
}

/// Round 7, item 1: each dialog is a wait. Folder `first` gains a stream during the first dialog
/// (for another item) and goes to a second dialog; folder `second` gains one during that second
/// dialog and goes to a third. Neither reaches the shell, and both streams survive.
#[test]
fn folder_stream_added_during_second_dialog_needs_consent() {
    for decision in [
        NonRecyclableDecision::SkipAll,
        NonRecyclableDecision::Cancel,
    ] {
        let root = TempRoot::create("r7-dir-stream-loop");
        let first = root.path().join("first");
        let second = root.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(root.path().join("other.txt"), b"OTHER").unwrap();
        let other_wp = wp(&root.path().join("other.txt"));
        let opts = FileOpOptions {
            hooks: FileOpTestHooks {
                can_recycle_override: Some(Arc::new(move |p| p != &other_wp)),
                ..Default::default()
            },
            ..Default::default()
        };
        let prompts = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let (prompts_c, first_c, second_c) = (Arc::clone(&prompts), first.clone(), second.clone());
        let mut cb = SimpleCallbacks::new(move |p| match p {
            FileOpPrompt::NonRecyclable { items } => {
                let mut seen = prompts_c.lock().unwrap();
                match seen.len() {
                    0 => write_ads(&first_c, ":tag:$DATA", b"FIRST"),
                    1 => write_ads(&second_c, ":tag:$DATA", b"SECOND"),
                    _ => {}
                }
                seen.push(items.iter().map(|i| String::from_utf16_lossy(i)).collect());
                PromptReply::NonRecyclable(if seen.len() < 3 {
                    NonRecyclableDecision::SkipAll
                } else {
                    decision
                })
            }
            _ => default_prompt(p),
        });
        let rep = recycle_bin_delete(
            alloc_op_id(),
            &[
                (wp(root.path()), w("other.txt")),
                (wp(root.path()), w("first")),
                (wp(root.path()), w("second")),
            ],
            Arc::new(AtomicBool::new(false)),
            &opts,
            &mut cb,
            0,
        );
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 3, "{rep:?}");
        assert!(
            prompts[0].iter().all(|p| p.ends_with("other.txt")),
            "{prompts:?}"
        );
        assert!(
            prompts[1].len() == 1 && prompts[1][0].ends_with("first"),
            "{prompts:?}"
        );
        assert!(
            prompts[2].len() == 1 && prompts[2][0].ends_with("second"),
            "{prompts:?}"
        );
        let acc = rep.recycle.as_ref().unwrap();
        assert_eq!((acc.recycled, acc.deleted_permanently), (0, 0), "{rep:?}");
        assert_eq!(
            read_dir_ads(&first, ":tag:$DATA").as_deref(),
            Some(b"FIRST".as_slice())
        );
        assert_eq!(
            read_dir_ads(&second, ":tag:$DATA").as_deref(),
            Some(b"SECOND".as_slice())
        );
        assert!(root.path().join("other.txt").exists());
    }
}
