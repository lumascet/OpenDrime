//! `drime-od selftest`: exercises the Cloud Files layer against a temporary sync root with a
//! fake provider (no network): placeholder creation, hydration via FETCH_DATA, rename/delete
//! notifications, dehydration.

use crate::cf;
use anyhow::{bail, ensure, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use windows::Win32::Storage::CloudFilters::*;

const SIZE: u64 = 3 * 1024 * 1024 + 1234; // not 4K aligned on purpose

fn byte_at(i: u64) -> u8 {
    (i.wrapping_mul(2654435761) >> 13) as u8
}

static FETCHES: AtomicUsize = AtomicUsize::new(0);
static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "system" fn fetch(info: *const CF_CALLBACK_INFO, params: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    let fd = (*params).Anonymous.FetchData;
    let (off, len) = (fd.RequiredFileOffset as u64, fd.RequiredLength as u64);
    FETCHES.fetch_add(1, Ordering::SeqCst);
    // answer from another thread, like the real engine does
    std::thread::spawn(move || {
        let size = d.file_size as u64;
        let end = (off + len).min(size);
        let mut pos = off / 4096 * 4096;
        while pos < end {
            let stop = (pos + 1024 * 1024).min(end);
            let stop = if stop == size { stop } else { (stop.div_ceil(4096) * 4096).min(size) };
            let buf: Vec<u8> = (pos..stop).map(byte_at).collect();
            if let Err(e) = cf::transfer_data(&d.keys, pos, &buf, cf::STATUS_SUCCESS) {
                EVENTS.lock().unwrap().push(format!("transfer error: {e:#}"));
                return;
            }
            pos = stop;
        }
    });
}

unsafe extern "system" fn del(info: *const CF_CALLBACK_INFO, _p: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    EVENTS.lock().unwrap().push(format!("delete {}", String::from_utf8_lossy(&d.identity)));
    let _ = cf::ack_delete(&d.keys, true);
}

unsafe extern "system" fn ren(info: *const CF_CALLBACK_INFO, p: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    let r = (*p).Anonymous.Rename;
    let t = r.TargetPath.to_string().unwrap_or_default();
    EVENTS.lock().unwrap().push(format!("rename {} -> {}", String::from_utf8_lossy(&d.identity), t));
    let _ = cf::ack_rename(&d.keys, true);
}

unsafe extern "system" fn dehy(info: *const CF_CALLBACK_INFO, _p: *const CF_CALLBACK_PARAMETERS) {
    let d = cf::read_info(info);
    let _ = cf::ack_dehydrate(&d.keys, &d.identity, true);
}

pub fn run() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drime-od-selftest-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    let root = PathBuf::from(std::fs::canonicalize(&root)?.to_string_lossy().trim_start_matches(r"\\?\"));
    println!("sync root: {}", root.display());
    cf::register(&root)?;
    let result = (|| -> Result<()> {
        let conn = cf::connect(&root, &[
            (CF_CALLBACK_TYPE_FETCH_DATA, fetch as cf::Callback),
            (CF_CALLBACK_TYPE_NOTIFY_DELETE, del),
            (CF_CALLBACK_TYPE_NOTIFY_RENAME, ren),
            (CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, dehy),
        ], false)?;
        let ft = cf::filetime(Some("2026-11-18T20:00:00Z"));
        let res = cf::create_placeholders(&root, &[
            cf::NewPlaceholder { name: "dir".into(), identity: b"d:1".to_vec(), is_dir: true, size: 0, mtime: ft },
            cf::NewPlaceholder { name: "big.bin".into(), identity: b"d:2".to_vec(), is_dir: false, size: SIZE, mtime: ft },
        ]);
        for r in res {
            r?;
        }
        cf::create_placeholders(&root.join("dir"), &[cf::NewPlaceholder { name: "inner.txt".into(), identity: b"d:3".to_vec(), is_dir: false, size: 10, mtime: ft }])
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        let big = root.join("big.bin");
        ensure!(cf::is_dehydrated(&big), "new placeholder should be dehydrated");
        let info = cf::placeholder_info(&big)?.ok_or_else(|| anyhow::anyhow!("not a placeholder"))?;
        ensure!(info.identity == b"d:2" && info.in_sync, "placeholder info: {info:?}");
        println!("ok  placeholders created, identity + in-sync readable");

        // hydrate by reading
        let data = std::fs::read(&big)?;
        ensure!(data.len() as u64 == SIZE, "size {}", data.len());
        if let Some(i) = (0..SIZE).find(|&i| data[i as usize] != byte_at(i)) {
            bail!("content mismatch at byte {i}");
        }
        ensure!(!cf::is_dehydrated(&big), "should be hydrated now");
        println!("ok  hydration: {} bytes correct in {} fetch callback(s)", SIZE, FETCHES.load(Ordering::SeqCst));

        cf::dehydrate(&big)?;
        ensure!(cf::is_dehydrated(&big), "dehydrate failed");
        println!("ok  dehydrate");

        cf::update_placeholder(&big, b"d:22", false, SIZE, ft, true)?;
        ensure!(cf::placeholder_info(&big)?.unwrap().identity == b"d:22", "identity not updated");
        println!("ok  update placeholder identity");

        // an edit that grows the file, then "uploaded": the recorded cloud size must follow, or a
        // later free + re-read only fetches the old length and keeps stale local bytes after it
        {
            let p = root.join("grow.bin");
            cf::create_placeholders(&root, &[cf::NewPlaceholder { name: "grow.bin".into(), identity: b"d:5".to_vec(), is_dir: false, size: 5000, mtime: ft }])
                .into_iter().collect::<Result<Vec<_>>>()?;
            let _ = std::fs::read(&p)?; // hydrate 5000 bytes
            use std::io::Write;
            std::fs::OpenOptions::new().append(true).open(&p)?.write_all(&vec![7u8; 20000])?;
            // (the provider's own writes do not clear in-sync; real edits come from other processes)
            cf::update_placeholder_meta(&p, b"d:5", 25000)?;
            ensure!(cf::placeholder_info(&p)?.unwrap().in_sync, "not in sync after recording the upload");
            cf::dehydrate(&p)?;
            let back = std::fs::read(&p)?;
            ensure!(back.len() == 25000, "re-read length {}", back.len());
            if let Some(i) = (0..25000u64).find(|&i| back[i as usize] != byte_at(i)) {
                bail!("re-read byte {i} came from stale local data, not the cloud");
            }
            println!("ok  grown file: recorded size updated, free + re-read fetches all 25000 bytes");
        }

        // our own process: Windows should not notify the provider about its own operations
        std::fs::rename(root.join("dir").join("inner.txt"), root.join("dir").join("own.txt"))?;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let own_events = EVENTS.lock().unwrap().len();
        // another process (like Explorer): must be notified
        let st = { use std::os::windows::process::CommandExt; std::process::Command::new("cmd").raw_arg("/c").raw_arg(format!("ren \"{}\" renamed.txt && del /q \"{}\"", root.join("dir").join("own.txt").display(), root.join("dir").join("renamed.txt").display())).status()? };
        ensure!(st.success(), "cmd ren/del failed");
        // local new file -> convert to placeholder
        let local = root.join("local.txt");
        std::fs::write(&local, b"hello")?;
        ensure!(cf::placeholder_info(&local)?.is_none(), "plain file reported as placeholder");
        cf::convert_to_placeholder(&local, b"d:9")?;
        ensure!(cf::placeholder_info(&local)?.unwrap().in_sync, "converted file not in sync");
        std::fs::write(&local, b"hello again")?;
        ensure!(!cf::placeholder_info(&local)?.unwrap().in_sync, "modified file still in sync");
        cf::set_in_sync(&local)?;
        println!("ok  convert local file, edit clears in-sync, set in-sync");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let ev = EVENTS.lock().unwrap().clone();
        println!("    own-process rename produced {own_events} notification(s)");
        ensure!(ev.iter().any(|e| e.starts_with("rename d:3")), "no rename notification: {ev:?}");
        ensure!(ev.iter().any(|e| e.starts_with("delete d:3")), "no delete notification: {ev:?}");
        ensure!(!ev.iter().any(|e| e.starts_with("transfer error")), "{ev:?}");
        println!("ok  rename + delete notifications: {ev:?}");
        drop(conn);
        Ok(())
    })();
    let _ = cf::unregister(&root);
    let _ = std::fs::remove_dir_all(&root);
    result?;
    println!("selftest passed");
    Ok(())
}
