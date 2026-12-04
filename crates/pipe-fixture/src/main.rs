//! Test-only named-pipe fixture.
//!
//! `server <name> <count>`: overlapped pipe server (ReadFile + GetOverlappedResult, like the
//! launcher's PolledPipeSocket); echoes each received buffer back reversed, `count` times.
//! `client <name> <hex>...`: writes each payload, prints each reply as hex.

use std::io::Write;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE,
    HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::CreateEventW;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pipe_path(name: &str) -> Vec<u16> {
    wide(&format!(r"\\.\pipe\{name}"))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("bad hex")).collect()
}

/// Waits for an overlapped operation that may have returned ERROR_IO_PENDING; returns bytes transferred.
unsafe fn finish(h: HANDLE, ok: i32, ov: &mut OVERLAPPED) -> u32 {
    if ok == 0 {
        let err = GetLastError();
        if err != ERROR_IO_PENDING && err != ERROR_PIPE_CONNECTED {
            panic!("overlapped op failed: {err}");
        }
        if err == ERROR_PIPE_CONNECTED {
            return 0;
        }
    }
    let mut n = 0u32;
    if GetOverlappedResult(h, ov, &mut n, 1) == 0 {
        panic!("GetOverlappedResult failed: {}", GetLastError());
    }
    n
}

fn server(name: &str, count: usize) {
    unsafe {
        let h = CreateNamedPipeW(
            pipe_path(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            65536,
            65536,
            0,
            null_mut(),
        );
        assert!(h != INVALID_HANDLE_VALUE, "CreateNamedPipeW failed: {}", GetLastError());
        println!("ready");
        std::io::stdout().flush().unwrap();

        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = CreateEventW(null_mut(), 1, 0, null_mut());
        let ok = ConnectNamedPipe(h, &mut ov);
        finish(h, ok, &mut ov);

        let mut buf = vec![0u8; 65536];
        for _ in 0..count {
            let ok = ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, null_mut(), &mut ov);
            let n = finish(h, ok, &mut ov) as usize;
            let mut reply = buf[..n].to_vec();
            reply.reverse();
            let ok = WriteFile(h, reply.as_ptr(), reply.len() as u32, null_mut(), &mut ov);
            finish(h, ok, &mut ov);
        }
        CloseHandle(ov.hEvent);
        CloseHandle(h);
    }
}

fn client(name: &str, payloads: &[String]) {
    unsafe {
        let h = CreateFileW(
            pipe_path(name).as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null_mut(),
            OPEN_EXISTING,
            0,
            null_mut(),
        );
        assert!(h != INVALID_HANDLE_VALUE, "CreateFileW failed: {}", GetLastError());
        let mut buf = vec![0u8; 65536];
        for p in payloads {
            let data = unhex(p);
            let mut n = 0u32;
            assert!(WriteFile(h, data.as_ptr(), data.len() as u32, &mut n, null_mut()) != 0);
            assert!(ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut n, null_mut()) != 0);
            println!("{}", hex(&buf[..n as usize]));
        }
        CloseHandle(h);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("server") if args.len() == 3 => server(&args[1], args[2].parse().expect("count")),
        Some("client") if args.len() >= 3 => client(&args[1], &args[2..]),
        _ => {
            eprintln!("usage: pipe-fixture server <name> <count> | client <name> <hex>...");
            std::process::exit(2);
        }
    }
}
