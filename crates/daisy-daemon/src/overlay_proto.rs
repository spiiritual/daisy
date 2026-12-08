//! `mg.protocol.overlay`: the messages on `uplay_overlay_ipc_pipe_`, between Ubisoft's in-game `overlay64.dll` and the
//! launcher. Field numbers, wire types and `required`/`optional` are those of the descriptor embedded in
//! `overlay64.dll` (`proto_overlay/overlay.proto`, read from the installed DLL); only the subset daisy-daemon uses is
//! declared. Anything else the DLL sends (Apple keys, screenshots, video capture, game streaming, `LangChangeReq`,
//! `GetConfigurationReq`) decodes as an empty [`Req`] and is logged.
//!
//! `required` scalars are plain (always encoded, zeros included), as protoc's proto2 output writes them.

use prost::Message;

/// `IDC_ARROW`: the cursor the real launcher pushes right after `StartRsp`.
pub const CURSOR_ARROW: u32 = 32512;

// ───────────────────────────── envelopes ─────────────────────────────

/// DLL → launcher.
#[derive(Clone, PartialEq, Message)]
pub struct Upstream {
    #[prost(message, optional, tag = "1")]
    pub req: Option<Req>,
}

/// Launcher → DLL.
#[derive(Clone, PartialEq, Message)]
pub struct Downstream {
    #[prost(message, optional, tag = "1")]
    pub push: Option<Push>,
    #[prost(message, optional, tag = "2")]
    pub rsp: Option<Rsp>,
}

impl Downstream {
    pub fn rsp(rsp: Rsp) -> Self {
        Self { push: None, rsp: Some(rsp) }
    }

    pub fn push(push: Push) -> Self {
        Self { push: Some(push), rsp: None }
    }

    pub fn start_success(s: StartSuccessRsp) -> Self {
        Self::rsp(Rsp { start: Some(StartRsp { success: Some(s), failure: None }), ..Default::default() })
    }

    pub fn start_failure() -> Self {
        Self::rsp(Rsp { start: Some(StartRsp { success: None, failure: Some(StartFailureRsp {}) }), ..Default::default() })
    }

    pub fn resize_success(shared_memory_name: String, shared_memory_mutex_name: String) -> Self {
        let s = ResizeSuccessRsp { shared_memory_name, shared_memory_mutex_name };
        Self::rsp(Rsp { resize: Some(ResizeRsp { success: Some(s), failure: None }), ..Default::default() })
    }

    pub fn resize_failure() -> Self {
        Self::rsp(Rsp { resize: Some(ResizeRsp { success: None, failure: Some(ResizeFailureRsp {}) }), ..Default::default() })
    }

    pub fn view_updated(dirty: Vec<Rectangle>, version: u32) -> Self {
        Self::rsp(Rsp { view_updated: Some(ViewUpdatedRsp { dirty_rectangles: dirty, version }), ..Default::default() })
    }

    pub fn cursor_change(cursor_id: u32) -> Self {
        Self::push(Push { cursor_change: Some(CursorChangePush { cursor_id }), ..Default::default() })
    }

    pub fn ui_opened(success: bool) -> Self {
        Self::push(Push { ui_opened: Some(UiOpenedPush { success }), ..Default::default() })
    }

    pub fn ui_closed(success: bool) -> Self {
        Self::push(Push { ui_closed: Some(UiClosedPush { success }), ..Default::default() })
    }

    pub fn ime_clear_composition() -> Self {
        Self::push(Push { ime_clear_composition: Some(ImeClearCompositionPush {}), ..Default::default() })
    }

    pub fn ime_select_candidate(selected_candidate_index: u32) -> Self {
        Self::push(Push { ime_select_candidate: Some(ImeSelectCandidatePush { selected_candidate_index }), ..Default::default() })
    }
}

// ───────────────────────────── requests (DLL → launcher) ─────────────────────────────

/// `Req`: one field set per message.
#[derive(Clone, PartialEq, Message)]
pub struct Req {
    #[prost(message, optional, tag = "1")]
    pub start: Option<StartReq>,
    #[prost(message, optional, tag = "2")]
    pub resize: Option<ResizeReq>,
    #[prost(message, optional, tag = "3")]
    pub win32_key_message: Option<Win32KeyMessageReq>,
    #[prost(message, optional, tag = "5")]
    pub mouse_button_pressed: Option<MouseButtonPressedReq>,
    #[prost(message, optional, tag = "6")]
    pub mouse_button_released: Option<MouseButtonReleasedReq>,
    #[prost(message, optional, tag = "7")]
    pub mouse_moved: Option<MouseMovedReq>,
    #[prost(message, optional, tag = "8")]
    pub mouse_wheel_moved: Option<MouseWheelMovedReq>,
    #[prost(message, optional, tag = "10")]
    pub close_ui: Option<CloseUiReq>,
    #[prost(message, optional, tag = "11")]
    pub refresh_ui: Option<RefreshUiReq>,
    #[prost(message, optional, tag = "14")]
    pub mouse_double_click: Option<MouseDoubleClickReq>,
    #[prost(message, optional, tag = "15")]
    pub buffer_ready: Option<BufferReadyReq>,
    #[prost(message, optional, tag = "21")]
    pub update_fps: Option<UpdateFpsReq>,
    #[prost(message, optional, tag = "22")]
    pub focus_event: Option<FocusEventReq>,
    #[prost(message, optional, tag = "23")]
    pub ime_commit_text: Option<ImeCommitText>,
    #[prost(message, optional, tag = "24")]
    pub ime_set_composition: Option<ImeSetCompositionReq>,
    #[prost(message, optional, tag = "25")]
    pub ime_cancel_composition: Option<ImeCancelCompositionReq>,
    #[prost(message, optional, tag = "26")]
    pub ime_update_candidates: Option<ImeUpdateCandidatesReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct StartReq {
    #[prost(uint32, required, tag = "1")]
    pub width: u32,
    #[prost(uint32, required, tag = "2")]
    pub height: u32,
    #[prost(uint32, required, tag = "3")]
    pub pid: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct ResizeReq {
    #[prost(uint32, required, tag = "1")]
    pub width: u32,
    #[prost(uint32, required, tag = "2")]
    pub height: u32,
}

/// A raw Win32 keyboard message forwarded by the DLL (`WM_KEYDOWN`, `WM_CHAR`, …).
#[derive(Clone, PartialEq, Message)]
pub struct Win32KeyMessageReq {
    #[prost(int32, required, tag = "1")]
    pub message: i32,
    #[prost(int32, required, tag = "2")]
    pub w_param: i32,
    #[prost(int32, required, tag = "3")]
    pub l_param: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MouseButtonPressedReq {
    #[prost(int32, required, tag = "1")]
    pub button: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MouseButtonReleasedReq {
    #[prost(int32, required, tag = "1")]
    pub button: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MouseMovedReq {
    #[prost(int32, required, tag = "1")]
    pub x: i32,
    #[prost(int32, required, tag = "2")]
    pub y: i32,
    #[prost(int32, optional, tag = "3")]
    pub modifiers: Option<i32>,
    #[prost(bool, optional, tag = "4")]
    pub is_virtual: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MouseWheelMovedReq {
    #[prost(int32, required, tag = "1")]
    pub scroll_x: i32,
    #[prost(int32, required, tag = "2")]
    pub scroll_y: i32,
}

/// Seen live (`Req.14`, 11 times during a POC session, among right clicks).
#[derive(Clone, PartialEq, Message)]
pub struct MouseDoubleClickReq {
    #[prost(int32, required, tag = "1")]
    pub button: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct CloseUiReq {}

/// The DLL wants the whole surface again (e.g. its copy was lost with a device reset).
#[derive(Clone, PartialEq, Message)]
pub struct RefreshUiReq {}

#[derive(Clone, PartialEq, Message)]
pub struct ImeCommitText {
    #[prost(string, optional, tag = "1")]
    pub text: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ImeSetCompositionReq {
    #[prost(string, optional, tag = "1")]
    pub text: Option<String>,
    #[prost(int32, optional, tag = "2")]
    pub composition_start: Option<i32>,
    // 3: repeated IMECompositionUnderline (styling only; not passed on).
}

#[derive(Clone, PartialEq, Message)]
pub struct ImeCancelCompositionReq {}

#[derive(Clone, PartialEq, Message)]
pub struct ImeUpdateCandidatesReq {
    #[prost(string, repeated, tag = "1")]
    pub candidates: Vec<String>,
    #[prost(uint32, optional, tag = "2")]
    pub selected_index: Option<u32>,
}

/// The DLL has consumed the last `ViewUpdatedRsp`'s pixels; another update may follow.
#[derive(Clone, PartialEq, Message)]
pub struct BufferReadyReq {}

#[derive(Clone, PartialEq, Message)]
pub struct UpdateFpsReq {
    #[prost(uint32, required, tag = "1")]
    pub fps: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct FocusEventReq {
    #[prost(bool, optional, tag = "1")]
    pub focus: Option<bool>,
}

// ───────────────────────────── replies (launcher → DLL) ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct Rsp {
    #[prost(message, optional, tag = "1")]
    pub start: Option<StartRsp>,
    #[prost(message, optional, tag = "2")]
    pub resize: Option<ResizeRsp>,
    #[prost(message, optional, tag = "3")]
    pub view_updated: Option<ViewUpdatedRsp>,
}

#[derive(Clone, PartialEq, Message)]
pub struct StartRsp {
    #[prost(message, optional, tag = "1")]
    pub success: Option<StartSuccessRsp>,
    #[prost(message, optional, tag = "2")]
    pub failure: Option<StartFailureRsp>,
}

/// Where the DLL finds the BGRA surface (`width * height * 4` bytes, named file mapping) and its named mutex.
#[derive(Clone, PartialEq, Message)]
pub struct StartSuccessRsp {
    #[prost(string, required, tag = "1")]
    pub shared_memory_name: String,
    #[prost(string, required, tag = "2")]
    pub shared_memory_mutex_name: String,
    #[prost(uint32, required, tag = "3")]
    pub product_id: u32,
    #[prost(string, optional, tag = "4")]
    pub ubiservices_application_id: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub ubiservices_space_id: Option<String>,
    #[prost(bool, optional, tag = "6")]
    pub virtual_controls_enabled: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct StartFailureRsp {}

#[derive(Clone, PartialEq, Message)]
pub struct ResizeRsp {
    #[prost(message, optional, tag = "1")]
    pub success: Option<ResizeSuccessRsp>,
    #[prost(message, optional, tag = "2")]
    pub failure: Option<ResizeFailureRsp>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ResizeSuccessRsp {
    #[prost(string, required, tag = "1")]
    pub shared_memory_name: String,
    #[prost(string, required, tag = "2")]
    pub shared_memory_mutex_name: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ResizeFailureRsp {}

/// A dirty region of the surface, in pixels.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Rectangle {
    #[prost(uint32, required, tag = "1")]
    pub top_left_pos_x: u32,
    #[prost(uint32, required, tag = "2")]
    pub top_left_pos_y: u32,
    #[prost(uint32, required, tag = "3")]
    pub bottom_right_pos_x: u32,
    #[prost(uint32, required, tag = "4")]
    pub bottom_right_pos_y: u32,
}

impl Rectangle {
    /// The whole `width × height` surface (bottom-right exclusive).
    pub fn full(width: u32, height: u32) -> Self {
        Self { top_left_pos_x: 0, top_left_pos_y: 0, bottom_right_pos_x: width, bottom_right_pos_y: height }
    }
}

/// New pixels are in the surface: the DLL copies the dirty rectangles and answers with `BufferReadyReq`.
#[derive(Clone, PartialEq, Message)]
pub struct ViewUpdatedRsp {
    #[prost(message, repeated, tag = "1")]
    pub dirty_rectangles: Vec<Rectangle>,
    #[prost(uint32, required, tag = "2")]
    pub version: u32,
}

// ───────────────────────────── pushes (launcher → DLL) ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct Push {
    #[prost(message, optional, tag = "3")]
    pub cursor_change: Option<CursorChangePush>,
    #[prost(message, optional, tag = "5")]
    pub ui_opened: Option<UiOpenedPush>,
    #[prost(message, optional, tag = "6")]
    pub ui_closed: Option<UiClosedPush>,
    #[prost(message, optional, tag = "7")]
    pub ime_clear_composition: Option<ImeClearCompositionPush>,
    #[prost(message, optional, tag = "8")]
    pub ime_select_candidate: Option<ImeSelectCandidatePush>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ImeClearCompositionPush {}

#[derive(Clone, PartialEq, Message)]
pub struct ImeSelectCandidatePush {
    #[prost(uint32, required, tag = "1")]
    pub selected_candidate_index: u32,
}

/// A Win32 `IDC_*` cursor id ([`CURSOR_ARROW`]).
#[derive(Clone, PartialEq, Message)]
pub struct CursorChangePush {
    #[prost(uint32, required, tag = "1")]
    pub cursor_id: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct UiOpenedPush {
    #[prost(bool, required, tag = "1")]
    pub success: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct UiClosedPush {
    #[prost(bool, required, tag = "1")]
    pub success: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn up(req: Req) -> Vec<u8> {
        Upstream { req: Some(req) }.encode_to_vec()
    }

    fn down(hex: &str) -> Downstream {
        Downstream::decode(unhex(hex).as_slice()).unwrap()
    }

    #[test]
    fn start_req_is_upstream_1_req_1() {
        // Upstream.1 { Req.1 { 1: 1920, 2: 1080, 3: 4242 } }
        let hex = "0a0b 0a09 08800f 10b808 189221";
        let req = Req { start: Some(StartReq { width: 1920, height: 1080, pid: 4242 }), ..Default::default() };
        assert_eq!(up(req.clone()), unhex(hex));
        assert_eq!(Upstream::decode(unhex(hex).as_slice()).unwrap().req, Some(req));
    }

    #[test]
    fn input_requests_use_the_dll_field_numbers() {
        // Req.2 ResizeReq {1: 800, 2: 600}
        let resize = Req { resize: Some(ResizeReq { width: 800, height: 600 }), ..Default::default() };
        assert_eq!(up(resize), unhex("0a08 1206 08a006 10d804"));
        // Req.3 Win32KeyMessageReq {WM_KEYDOWN, VK_ESCAPE, 0}: zeros are encoded (required).
        let key = Req { win32_key_message: Some(Win32KeyMessageReq { message: 0x100, w_param: 0x1b, l_param: 0 }), ..Default::default() };
        assert_eq!(up(key), unhex("0a09 1a07 088002 101b 1800"));
        // Req.5 / Req.6 mouse buttons, Req.8 wheel (sint-free int32: -120 is a 10-byte varint).
        let pressed = Req { mouse_button_pressed: Some(MouseButtonPressedReq { button: 1 }), ..Default::default() };
        assert_eq!(up(pressed), unhex("0a04 2a02 0801"));
        let released = Req { mouse_button_released: Some(MouseButtonReleasedReq { button: 0 }), ..Default::default() };
        assert_eq!(up(released), unhex("0a04 3202 0800"));
        let wheel = Req { mouse_wheel_moved: Some(MouseWheelMovedReq { scroll_x: 0, scroll_y: -120 }), ..Default::default() };
        assert_eq!(up(wheel), unhex("0a0f 420d 0800 1088ffffffffffffffff01"));
        // Req.7 MouseMovedReq {x, y} with the optionals absent.
        let moved = Req { mouse_moved: Some(MouseMovedReq { x: 5, y: 6, modifiers: None, is_virtual: None }), ..Default::default() };
        assert_eq!(up(moved), unhex("0a06 3a04 0805 1006"));
        // Empty messages: Req.10 CloseUiReq, Req.15 BufferReadyReq.
        assert_eq!(up(Req { close_ui: Some(CloseUiReq {}), ..Default::default() }), unhex("0a02 5200"));
        assert_eq!(up(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }), unhex("0a02 7a00"));
        // Two-byte keys: Req.21 UpdateFpsReq {60}, Req.22 FocusEventReq {true}.
        assert_eq!(up(Req { update_fps: Some(UpdateFpsReq { fps: 60 }), ..Default::default() }), unhex("0a05 aa0102 083c"));
        assert_eq!(up(Req { focus_event: Some(FocusEventReq { focus: Some(true) }), ..Default::default() }), unhex("0a05 b20102 0801"));
    }

    #[test]
    fn double_click_refresh_and_ime_use_the_dll_field_numbers() {
        // Req.14 MouseDoubleClickReq {2}: what the POC logged as "unhandled req_field=14 len=6".
        let dbl = Req { mouse_double_click: Some(MouseDoubleClickReq { button: 2 }), ..Default::default() };
        assert_eq!(up(dbl), unhex("0a04 7202 0802"));
        assert_eq!(up(Req { refresh_ui: Some(RefreshUiReq {}), ..Default::default() }), unhex("0a02 5a00"));
        // Req.23 IMECommitText {"a"}, Req.25 cancel, Req.24 {text, start}, Req.26 {[a, b], 1}.
        let commit = Req { ime_commit_text: Some(ImeCommitText { text: Some("a".into()) }), ..Default::default() };
        assert_eq!(up(commit), unhex("0a06 ba0103 0a0161"));
        assert_eq!(up(Req { ime_cancel_composition: Some(ImeCancelCompositionReq {}), ..Default::default() }), unhex("0a03 ca0100"));
        let comp = Req { ime_set_composition: Some(ImeSetCompositionReq { text: Some("x".into()), composition_start: Some(1) }), ..Default::default() };
        assert_eq!(up(comp), unhex("0a08 c20105 0a0178 1001"));
        let cands = Req {
            ime_update_candidates: Some(ImeUpdateCandidatesReq { candidates: vec!["a".into(), "b".into()], selected_index: Some(1) }),
            ..Default::default()
        };
        assert_eq!(up(cands), unhex("0a0b d20108 0a0161 0a0162 1001"));
        // Push.7 / Push.8.
        assert_eq!(Downstream::ime_clear_composition().encode_to_vec(), unhex("0a02 3a00"));
        assert_eq!(Downstream::ime_select_candidate(3).encode_to_vec(), unhex("0a04 4202 0803"));
    }

    #[test]
    fn negative_l_param_round_trips() {
        // Key-up lParams have bit 31 set.
        let m = Win32KeyMessageReq { message: 0x101, w_param: 0x1b, l_param: 0xC001_0001u32 as i32 };
        assert_eq!(Win32KeyMessageReq::decode(m.encode_to_vec().as_slice()).unwrap(), m);
    }

    #[test]
    fn unknown_requests_decode_as_empty() {
        // Req.12 GetConfigurationReq, which we don't declare: an empty Req, not an error.
        let u = Upstream::decode(unhex("0a02 6200").as_slice()).unwrap();
        assert_eq!(u.req, Some(Req::default()));
    }

    #[test]
    fn start_rsp_is_downstream_2_rsp_1() {
        let hex = "1212 0a10 0a0e 0a0161 120162 18b30e 220178 3000";
        let s = StartSuccessRsp {
            shared_memory_name: "a".into(),
            shared_memory_mutex_name: "b".into(),
            product_id: 1843,
            ubiservices_application_id: Some("x".into()),
            ubiservices_space_id: None,
            virtual_controls_enabled: Some(false),
        };
        assert_eq!(Downstream::start_success(s.clone()).encode_to_vec(), unhex(hex));
        assert_eq!(down(hex).rsp.unwrap().start.unwrap().success, Some(s));
        // Rsp.1.2 failure.
        assert_eq!(Downstream::start_failure().encode_to_vec(), unhex("1204 0a02 1200"));
    }

    #[test]
    fn resize_rsp_is_downstream_2_rsp_2() {
        assert_eq!(Downstream::resize_success("a".into(), "b".into()).encode_to_vec(), unhex("120a 1208 0a06 0a0161 120162"));
        assert_eq!(Downstream::resize_failure().encode_to_vec(), unhex("1204 1202 1200"));
    }

    #[test]
    fn view_updated_rsp_is_downstream_2_rsp_3() {
        // Rsp.3 {1: [{0, 0, 640, 360}], 2: 1}: a zero corner is still encoded.
        let hex = "1210 1a0e 0a0a 0800 1000 188005 20e802 1001";
        assert_eq!(Downstream::view_updated(vec![Rectangle::full(640, 360)], 1).encode_to_vec(), unhex(hex));
        let v = down(hex).rsp.unwrap().view_updated.unwrap();
        assert_eq!((v.dirty_rectangles, v.version), (vec![Rectangle::full(640, 360)], 1));
    }

    #[test]
    fn pushes_are_downstream_1() {
        // Push.3 CursorChangePush {32512}
        assert_eq!(Downstream::cursor_change(CURSOR_ARROW).encode_to_vec(), unhex("0a06 1a04 0880fe01"));
        // Push.5 UiOpenedPush {true}, Push.6 UiClosedPush {true}
        assert_eq!(Downstream::ui_opened(true).encode_to_vec(), unhex("0a04 2a02 0801"));
        assert_eq!(Downstream::ui_closed(true).encode_to_vec(), unhex("0a04 3202 0801"));
        assert_eq!(down("0a04 3202 0801").push.unwrap().ui_closed, Some(UiClosedPush { success: true }));
    }
}
