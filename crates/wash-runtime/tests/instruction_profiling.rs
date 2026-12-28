#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{fs, hint::black_box, process::Command, sync::mpsc, thread};

#[allow(dead_code)]
#[path = "../benches/common/instructions.rs"]
mod instructions;

#[inline(never)]
fn outside_window() {
    for index in 0_u64..512 {
        black_box(index.wrapping_mul(17).rotate_left(3));
    }
}

#[inline(never)]
fn profiled_request() -> u64 {
    let mut total = 0_u64;
    for index in 0_u64..10_000 {
        total = black_box(total.wrapping_add(black_box(index)));
    }
    total
}

fn run_child() {
    let (ready, readiness) = mpsc::channel();
    let (request, requests) = mpsc::channel();
    let (reply, replies) = mpsc::channel();
    let worker = thread::spawn(move || {
        outside_window();
        ready.send(()).unwrap();
        requests.recv().unwrap();
        reply.send(profiled_request()).unwrap();
        requests.recv().unwrap();
        outside_window();
    });
    readiness.recv().unwrap();
    outside_window();
    let answer = instructions::measure(|| {
        request.send(()).unwrap();
        replies.recv().unwrap()
    });
    assert_eq!(answer, 49_995_000);
    outside_window();
    request.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
#[ignore = "requires Valgrind on Linux"]
fn profiles_existing_workers_and_excludes_setup_and_teardown() {
    if std::env::var_os("WASH_PROFILING_TEST_CHILD").is_some() {
        run_child();
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let output = Command::new("valgrind")
        .args([
            "--tool=callgrind",
            "--separate-threads=yes",
            "--cache-sim=no",
            "--compress-strings=no",
        ])
        .args(instructions::CALLGRIND_ARGS.map(|argument| format!("--{argument}")))
        .arg(format!(
            "--callgrind-out-file={}/callgrind.%p",
            directory.path().display()
        ))
        .arg(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "profiles_existing_workers_and_excludes_setup_and_teardown",
        ])
        .env("WASH_PROFILING_TEST_CHILD", "1")
        .output()
        .expect("failed to run Valgrind");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let profiles: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let worker = profiles
        .iter()
        .find(|profile| {
            profile
                .lines()
                .any(|line| line.starts_with("fn=") && line.contains("profiled_request"))
        })
        .expect("the worker's request body was not profiled");
    let total = worker
        .lines()
        .find_map(|line| line.strip_prefix("totals: "))
        .expect("worker profile has no instruction total");
    assert!(
        total
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 0
    );
    assert!(
        profiles
            .iter()
            .all(|profile| !profile.contains("outside_window")),
        "setup or teardown leaked into the profile"
    );
}
