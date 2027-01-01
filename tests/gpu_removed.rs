//! What a driver restart does to `pod[gpu]` on Windows (issue #91): Windows
//! removes the process's Direct3D 12 device. Unlike `destroy` (see
//! `gpu_lost.rs`), wgpu has to find out, and the card can't be opened again
//! while anything holds the removed device. Also runs on Windows' own software
//! GPU. In a test binary of its own because it sets `FLOCK_GPU`.
#![cfg(windows)]

use std::process::Command;
use std::time::Duration;

use flock::gpu::device::{adapters, gpu, with_device};
use flock::Session;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D12::ID3D12Device5;

const FNS: &str = "fn twice(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }
fn total(xs: [f32]) -> f32 { return reduce(xs, (a, b) => a + b) }
let xs: [f32] = map(0..1000, (i) => f32(i))";

fn remove_device() {
    with_device(|device| unsafe {
        let device = device.as_hal::<wgpu::hal::api::Dx12>().expect("DX12");
        let device: ID3D12Device5 = device.raw_device().cast().expect("Windows 10 or later");
        device.RemoveDevice();
    });
}

fn run(session: &mut Session, source: &str) {
    let r = session.run(source);
    r.map_err(|e| format!("{}\n{:?}", e.message, e.notes))
        .unwrap();
}

/// With the GPU that `FLOCK_GPU` names.
fn all_cases() {
    let mut s = Session::new(Box::new(std::io::sink()), false, false);
    run(&mut s, FNS);
    let works = "assert(await pod[gpu] total(xs) == 499500.0)";
    run(&mut s, works);
    let first = gpu().unwrap().info.clone();
    assert_eq!(first.backend, wgpu::Backend::Dx12, "{first:?}");
    let same_card = || {
        let now = gpu().unwrap().info.clone();
        assert_eq!((now.backend, &now.name), (first.backend, &first.name));
    };
    for _ in 0..3 {
        remove_device();
        run(&mut s, works);
        same_card();
    }
    // Results that are still on the GPU must not keep it from opening again.
    run(
        &mut s,
        "let kept = pod[gpu] twice(xs)\nlet late = pod[gpu] twice(xs)",
    );
    std::thread::sleep(Duration::from_millis(500)); // both are submitted
    remove_device();
    // The first to find out.
    let e = s.run("show(len(await late))").unwrap_err();
    assert!(e.message.starts_with("the GPU was lost"), "{}", e.message);
    run(&mut s, works);
    same_card();
    run(&mut s, "assert(await kept else [f32(5)] == [f32(5)])");
}

/// Runs `all_cases` in this process.
#[test]
#[ignore = "started by a_removed_device_is_opened_again"]
fn child() {
    let thread = std::thread::Builder::new()
        .stack_size(flock::STACK_SIZE)
        .spawn(|| {
            flock::interp::pool::has_big_stack();
            all_cases();
        })
        .unwrap();
    thread.join().unwrap();
}

/// By API, and by number: another entry can have that number while one is
/// missing from the list.
#[test]
fn a_removed_device_is_opened_again() {
    let (list, _) = adapters();
    let dx12 = |n: &usize| list[n - 1].backend == wgpu::Backend::Dx12;
    let Some(last) = (1..=list.len()).filter(dx12).last() else {
        assert!(std::env::var_os("CI").is_none(), "no DX12 on CI");
        eprintln!("note: no DX12 here, skipping");
        return;
    };
    for choice in ["dx12".to_string(), last.to_string()] {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .env("FLOCK_GPU", &choice)
            .output()
            .unwrap();
        let (shown, errors) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.status.success() && shown.contains("1 passed"),
            "FLOCK_GPU={choice}\n{shown}\n{errors}"
        );
    }
}
