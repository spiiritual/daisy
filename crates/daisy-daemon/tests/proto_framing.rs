use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use prost::Message;
use tokio::io::{AsyncRead, ReadBuf};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::proto::*;
use daisy_daemon::MAX_FRAME_LEN;

/// Hands out at most one byte per read, to exercise reassembly of split frames.
struct OneByte(Vec<u8>, usize);

impl AsyncRead for OneByte {
    fn poll_read(mut self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.1 < self.0.len() && buf.remaining() > 0 {
            let b = self.0[self.1];
            buf.put_slice(&[b]);
            self.1 += 1;
        }
        Poll::Ready(Ok(()))
    }
}

/// A hand-built protobuf message: `pb().v(tag, varint).b(tag, bytes).0`.
struct Pb(Vec<u8>);

fn pb() -> Pb {
    Pb(Vec::new())
}

impl Pb {
    fn varint(mut self, mut v: u64) -> Self {
        while v >= 0x80 {
            self.0.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
        self
    }

    fn v(self, tag: u32, v: u64) -> Self {
        self.varint((tag as u64) << 3).varint(v)
    }

    fn b(self, tag: u32, b: &[u8]) -> Self {
        let mut s = self.varint(((tag as u64) << 3) | 2).varint(b.len() as u64);
        s.0.extend_from_slice(b);
        s
    }
}

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

#[tokio::test]
async fn framing_roundtrip_and_split_reads() {
    let mut wire = Vec::new();
    write_frame(&mut wire, b"hello").await.unwrap();
    write_frame(&mut wire, &[]).await.unwrap();
    write_frame(&mut wire, &[7u8; 300]).await.unwrap();
    assert_eq!(&wire[..9], &[0, 0, 0, 5, b'h', b'e', b'l', b'l', b'o']);

    let mut r = OneByte(wire, 0);
    assert_eq!(read_frame(&mut r).await.unwrap().unwrap(), b"hello");
    assert_eq!(read_frame(&mut r).await.unwrap().unwrap(), Vec::<u8>::new());
    assert_eq!(read_frame(&mut r).await.unwrap().unwrap(), vec![7u8; 300]);
    assert!(read_frame(&mut r).await.unwrap().is_none());
}

#[tokio::test]
async fn framing_rejects_oversized_and_truncated() {
    let too_big = ((MAX_FRAME_LEN + 1) as u32).to_be_bytes().to_vec();
    let err = read_frame(&mut OneByte(too_big, 0)).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let mut truncated = 10u32.to_be_bytes().to_vec();
    truncated.extend_from_slice(b"abc");
    let err = read_frame(&mut OneByte(truncated, 0)).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    let err = read_frame(&mut OneByte(vec![0, 0], 0)).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    let mut sink = Vec::new();
    let err = write_frame(&mut sink, &vec![0u8; MAX_FRAME_LEN + 1]).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn game_start_progress_and_result_wire_match() {
    let frames: Vec<Vec<u8>> = GameStartOut::handshake(OverlayInjectionMethod::Sdk).iter().map(|m| m.encode_to_vec()).collect();
    assert_eq!(frames.len(), 3);
    // 1.5.1.1 {1:3, 2:123, 3:0, 4:0, 5:0} — 18 bytes, zeros encoded explicitly.
    assert_eq!(frames[0], hex("0a10 2a0e 0a0c 0a0a 0803 107b 1800 2000 2800"));
    // 1.5.1.1 {1:1, 2:113, 3:0, 4:1, 5:0}
    assert_eq!(frames[1], hex("0a10 2a0e 0a0c 0a0a 0801 1071 1800 2001 2800"));
    // 2.1 {1:1, 2:0, 8:3, 9 {1 {step 1/113}, 1 {step 3/123}}} — 36 bytes.
    assert_eq!(
        frames[2],
        hex("1222 0a20 0801 1000 4003 4a18 0a0a 0801 1071 1800 2001 2800 0a0a 0803 107b 1800 2000 2800")
    );
    // StartGrantedRsp {1: overlayEnabled, 2: windowedMode, 8: overlayInjectionMethod, 9: hotkeys}: only 1 and 8 move.
    let result = |m| GameStartOut::handshake(m)[2].encode_to_vec();
    assert_eq!(result(OverlayInjectionMethod::Default), hex("1222 0a20 0801 1000 4002 4a18 0a0a 0801 1071 1800 2001 2800 0a0a 0803 107b 1800 2000 2800"));
    assert_eq!(result(OverlayInjectionMethod::None), hex("1222 0a20 0800 1000 4001 4a18 0a0a 0801 1071 1800 2001 2800 0a0a 0803 107b 1800 2000 2800"));
}

#[test]
fn game_start_in_extracts_steam_block() {
    let blob = pb().v(1, 2).b(5, &[0xab; 4]).0;
    let t7 = pb().v(1, 99).b(2, b"B64TICKET").0;
    let steam = pb().b(1, b"7656119800000000").b(2, &blob).b(3, b"7656119800000000").v(4, 359550).b(7, &t7);
    let steam = steam.b(9, b"deadbeef").v(11, 1).b(12, b"C:\\Games\\Siege").0;
    let info = pb().v(1, 13423).v(2, 1843).v(4, 1).b(10, b"C:\\Games\\Siege\\RainbowSix.exe");
    let info = info.b(11, b" -uplay_steam_mode").v(12, 134408173427808777).v(17, 2).b(22, &steam).b(23, &[]).0;
    let top = pb().b(1, &pb().b(1, &info).0).0;

    let msg = GameStartIn::decode(top.as_slice()).unwrap();
    let info = msg.info().expect("game start info");
    assert_eq!(info.launcher_build, Some(13423));
    assert_eq!(info.product_id, Some(1843));
    assert_eq!(info.game_args.as_deref(), Some(&b" -uplay_steam_mode"[..]));
    let steam = info.steam.as_ref().unwrap();
    assert_eq!(steam.steam_id.as_deref(), Some("7656119800000000"));
    assert_eq!(steam.app_id, Some(359550));
    assert_eq!(steam.auth_blob.as_deref(), Some(&blob[..]), "22.2 is kept as its raw serialized bytes");
    assert_eq!(steam.auth_blob_fields().unwrap().data.as_deref(), Some(&[0xab; 4][..]));
    assert_eq!(steam.ticket_b64.as_ref().unwrap().ticket.as_deref(), Some("B64TICKET"));
    assert_eq!(steam.session_ticket_hex.as_deref(), Some("deadbeef"));
    assert_eq!(steam.game_dir.as_deref(), Some(&b"C:\\Games\\Siege"[..]));
}

#[test]
fn process_reg_roundtrip() {
    let top = pb().b(2, &pb().v(1, 1843).v(2, 4242).v(3, 33556736).v(5, 1).0).0;

    let reg = ApiProcessIn::decode(top.as_slice()).unwrap().register.unwrap();
    assert_eq!((reg.product_id, reg.pid, reg.api_version, reg.unknown5), (1843, 4242, 33556736, 1));

    let out = ApiProcessOut::registered(OverlayInjectionMethod::Sdk).encode_to_vec();
    // 13 {1:1, 3:1, 4:3, 6:0} — 10 bytes as captured: InitProcessRsp {result, overlayEnabled, overlayInjectionMethod, devmode}.
    assert_eq!(out, hex("6a08 0801 1801 2003 3000"));
    assert_eq!(ApiProcessOut::registered(OverlayInjectionMethod::Default).encode_to_vec(), hex("6a08 0801 1801 2002 3000"));
    assert_eq!(ApiProcessOut::registered(OverlayInjectionMethod::None).encode_to_vec(), hex("6a08 0801 1800 2001 3000"));
}

#[test]
fn ipc_init_product_overlay_store_roundtrip() {
    // Requests as captured.
    let product_req = hex("ba01 06 0a04 08808004");
    let req = IpcReq::decode(product_req.as_slice()).unwrap();
    assert_eq!(req.product.unwrap().header.unwrap().req_id, 65536);

    let overlay_req = hex("4208 1a06 08808030 1006");
    let req = IpcReq::decode(overlay_req.as_slice()).unwrap();
    let ov = req.overlay.unwrap().body.unwrap();
    assert_eq!((ov.req_id, ov.kind), (786432, 6));

    let av = pb().v(1, 327680).b(2, b"00000000-0000-0000-0000-000000000000").v(3, 2).0;
    let top = pb().b(10, &pb().b(1, &av).0).0;
    let a = IpcReq::decode(top.as_slice()).unwrap().avatar.unwrap().body.unwrap();
    assert_eq!((a.req_id, a.profile_id.as_str(), a.size), (327680, "00000000-0000-0000-0000-000000000000", 2));

    let top = pb().b(1, &pb().v(1, 1843).v(2, 7084).v(3, 33556736).v(4, 1).v(5, 1).v(11, 1).0).0;
    let i = IpcReq::decode(top.as_slice()).unwrap().init.unwrap();
    assert_eq!((i.product_id, i.pid, i.api_version), (1843, 7084, 33556736));

    // Replies.
    let init_rsp = IpcRsp::init(InitRsp::new(
        Account {
            profile_id: "pid".into(),
            display_name: "Disp".into(),
            username: "user".into(),
            email: "e@x".into(),
            alt_name: "Disp".into(),
            country: "US".into(),
        },
        1843,
        vec![1843],
        "TICKET".into(),
    ));
    let bytes = init_rsp.encode_to_vec();
    let back = IpcRsp::decode(bytes.as_slice()).unwrap().init.unwrap();
    assert_eq!(back.result, 1);
    assert_eq!(back.product_id, 1843);
    assert_eq!(back.owned_products, vec![1843]);
    assert_eq!(back.ticket, "TICKET");
    let acct = back.account.unwrap();
    assert_eq!((acct.username.as_str(), acct.display_name.as_str(), acct.country.as_str()), ("user", "Disp", "US"));
    // Account wire tags from UplayDll.proto: 2 = username (0x12), 3 = nameOnPlatform/display_name (0x1a).
    let acct_bytes = acct.encode_to_vec();
    assert!(acct_bytes.windows(6).any(|w| w == b"\x12\x04user"), "tag 2 must be username");
    assert!(acct_bytes.windows(6).any(|w| w == b"\x1a\x04Disp"), "tag 3 must be nameOnPlatform (display_name)");
    assert_eq!(back.cd_keys.len(), 1, "base product carries an empty CD key entry");
    assert_eq!(back.cd_keys[0].cd_key, "");
    // Owned products are unpacked (one tag per id), as captured: 28 b3 0e = field 5 varint 1843.
    let i5 = bytes.windows(3).position(|w| w == [0x28, 0xb3, 0x0e]);
    assert!(i5.is_some(), "owned product ids must be unpacked varints");
    // 7:0 is encoded explicitly.
    assert!(bytes.windows(2).any(|w| w == [0x38, 0x00]));
    assert!(back.app.is_none());

    // 22 {1: app id} — `b2 01 26 0a 24 <36 bytes>`, as captured (38 bytes of payload).
    let app = "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40";
    let with_app = InitRsp::new(Account::default(), 1843, vec![1843], "T".into()).with_app_id(Some(app)).encode_to_vec();
    // ...then 23 {} (CrossBootInit, empty), the last field.
    let mut tail = vec![0xb2, 0x01, 0x26, 0x0a, 0x24];
    tail.extend_from_slice(app.as_bytes());
    tail.extend(hex("ba01 00"));
    assert!(with_app.ends_with(&tail), "field 22 as captured, then 23 {{}}");
    assert_eq!(InitRsp::decode(with_app.as_slice()).unwrap().app.unwrap().app_id, app);

    // 11–20 as captured, in tag order, between 9 and 22: 11 {1:0}, 12:0, 14 {1:0}, 15 {1:1,2:3} (overlay on, SDK),
    // 17 {1: "<dir>/savegames/<id>/1843/"}, 18 {2:1} (FriendInit: empty list, available), 19 {1:1,2:0}, 20 {2:1}.
    let path = "C:/Launcher/savegames/11111111-2222-3333-4444-555555555555/1843/";
    let full = InitRsp::new(Account::default(), 1843, vec![1843], "T".into())
        .with_savegames(Some(path.into()))
        .with_app_id(Some(app))
        .encode_to_vec();
    let mut mid = hex("5a02 0800 6000 7202 0800 7a04 0801 1003 8a01");
    mid.push(path.len() as u8 + 2);
    mid.extend([0x0a, path.len() as u8]);
    mid.extend_from_slice(path.as_bytes());
    mid.extend(hex("9201 0210 01 9a01 0408 0110 00 a201 0210 01"));
    mid.extend(&tail);
    assert!(full.ends_with(&mid), "InitRsp 11–23 laid out as captured, plus 18 and 23");
    // 15 follows the session's method: the game starter's injection is `15 {1:1, 2:2}`.
    let default = InitRsp::new(Account::default(), 3352, vec![3352], "T".into()).with_overlay(OverlayInjectionMethod::Default);
    assert!(default.encode_to_vec().windows(6).any(|w| w == hex("7a04 0801 1002").as_slice()));
    assert_eq!(InitRsp::decode(full.as_slice()).unwrap().savegames.unwrap().path, path);
    // Without a path, 17 is simply absent.
    assert!(!with_app.windows(2).any(|w| w == [0x8a, 0x01]));

    let p = IpcRsp::product(65536, vec![ProductEntry::base_game(1843)]).encode_to_vec();
    // 15 {1 {1:65536, 2:1, 3 {1:1843, 2:1, 3:1, 4:3, 6:1}}}
    assert_eq!(p, hex("7a15 0a13 08808004 1001 1a0b 08b30e 1001 1801 2003 3001"));

    let o = IpcRsp::overlay(786432).encode_to_vec();
    // 5 {3 {1:786432, 2:1}} — 10 bytes as captured.
    assert_eq!(o, hex("2a08 1a06 08808030 1001"));

    let s = IpcRsp::store(131072).encode_to_vec();
    // 14 {1 {1:131072, 2:1}} — empty catalogue.
    assert_eq!(s, hex("7208 0a06 08808008 1001"));
    let back = IpcRsp::decode(s.as_slice()).unwrap().store.unwrap().list.unwrap();
    assert_eq!(back.req_id, 131072);
    assert!(back.products.is_empty());

    let av = IpcRsp::avatar(983040, vec![1, 2, 3, 4]).encode_to_vec();
    let back = IpcRsp::decode(av.as_slice()).unwrap().avatar.unwrap().body.unwrap();
    assert_eq!((back.req_id, back.pixels.as_slice(), back.result), (983040, &[1u8, 2, 3, 4][..], 1));
}

#[test]
fn inspect_unknown_req_extracts_field_and_req_id() {
    let top = pb().b(42, &pb().b(1, &pb().v(1, 65540).0).0).0;
    assert_eq!(inspect_unknown_req(&top), Some((42, Some(65540))));

    // Overlay-style request id at <sub>.3.1 is found too.
    assert_eq!(inspect_unknown_req(&hex("4208 1a06 08808030 1006")), Some((8, Some(786432))));
    // No request id.
    assert_eq!(inspect_unknown_req(&pb().v(99, 5).0), Some((99, None)));
    // Garbage.
    assert_eq!(inspect_unknown_req(&[0xff]), None);
    assert_eq!(inspect_unknown_req(&[]), None);
}

#[test]
fn savegame_dir_matches_the_launcher_format() {
    use std::path::Path;
    let id = "11111111-2222-3333-4444-555555555555";
    // Forward slashes and a trailing slash, as in the captured InitRsp.17.
    assert_eq!(
        savegame_dir(Path::new(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher"), id, 1843).as_deref(),
        Some("C:/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/savegames/11111111-2222-3333-4444-555555555555/1843/")
    );
    // A trailing separator or a verbatim prefix doesn't change it.
    for dir in [r"C:\Launcher\", r"\\?\C:\Launcher", "C:/Launcher/"] {
        assert_eq!(savegame_dir(Path::new(dir), "abc", 1843).as_deref(), Some("C:/Launcher/savegames/abc/1843/"), "{dir}");
    }
    // Anything but a plain id is refused, so the path can't escape savegames/.
    for bad in ["", "..", "a/b", r"a\b", "a b", "x/../../y"] {
        assert_eq!(savegame_dir(Path::new(r"C:\L"), bad, 1843), None, "{bad:?}");
    }
}
