//! fuzz target：XCP 1.2 文件域全消息解码（docs/02 §4.6 / docs/07 §9）。
//!
//! 覆盖路径：FileBind / FileRefAnnounce / FilePullReq / FileChunk / FileAck /
//! FileEnd / FileError / FileCancel / FileExpand 全部 kind 0x58–0x60。
//! 断言目标：任意字节流均不得 panic，越界名/路径穿越/超限长度均返回 Err。
#![no_main]

use libfuzzer_sys::fuzz_target;
use xcontrol_proto::decode_file;
use xcontrol_proto::frame::kind;

fuzz_target!(|data: &[u8]| {
    for k in [
        kind::FILE_BIND,
        kind::FILE_REF_ANNOUNCE,
        kind::FILE_PULL_REQ,
        kind::FILE_CHUNK,
        kind::FILE_ACK,
        kind::FILE_END,
        kind::FILE_ERROR,
        kind::FILE_CANCEL,
        kind::FILE_EXPAND,
    ] {
        let _ = decode_file(k, data);
    }
});
