//! exec 读写帧测试。

use super::*;

/// 反向钉住:真工具帧(外部/内建)**不是**写/读调用 —— 否则工具回路直接哑掉。
#[test]
fn 工具帧不被当成_exec_调用() {
    let ext = include_bytes!("../../../tests/fixtures/tool_call_external_real.bin");
    assert!(parse_exec_write(ext).is_none(), "外部工具帧不是写调用");
    assert!(parse_exec_read(ext).is_none(), "外部工具帧不是读调用");
    let builtin = include_bytes!("../../../tests/fixtures/tool_call_builtin_real.bin");
    assert!(parse_exec_write(builtin).is_none(), "内建工具帧不是写调用");
    assert!(parse_exec_read(builtin).is_none(), "内建工具帧不是读调用");
}

/// 回执编码:字段号必须与 `agent.v1` schema 一致 —— 自己写自己解是白测,
/// 所以这里手解字节核对关键字段的位置。
#[test]
fn 写盘回执的字段号对齐_schema() {
    let ack = encode_write_success(42, "exec-1", "/assets/a.png", 73);
    // AgentClientMessage.2 = exec_client_message
    let ecm = Reader::new(&ack)
        .find_map(|(f, v)| match (f, v) {
            (2, PbValue::Len(s)) => Some(s),
            _ => None,
        })
        .expect("顶层必须有 field 2");
    let mut seen_id = None;
    let mut seen_exec_id = None;
    let mut wr = None;
    for (f, v) in Reader::new(ecm) {
        match (f, v) {
            (1, PbValue::Varint(n)) => seen_id = Some(n),
            (15, PbValue::Len(s)) => seen_exec_id = Some(String::from_utf8_lossy(s).to_string()),
            (3, PbValue::Len(s)) => wr = Some(s),
            _ => {}
        }
    }
    assert_eq!(seen_id, Some(42), "id 必须原样带回(field 1)");
    assert_eq!(
        seen_exec_id.as_deref(),
        Some("exec-1"),
        "exec_id 在 field 15"
    );
    // write_result.1 = write_success{1:path, 3:file_size}
    let ws = Reader::new(wr.expect("write_result 在 field 3"))
        .find_map(|(f, v)| match (f, v) {
            (1, PbValue::Len(s)) => Some(s),
            _ => None,
        })
        .expect("success 在 field 1");
    let mut path = None;
    let mut size = None;
    for (f, v) in Reader::new(ws) {
        match (f, v) {
            (1, PbValue::Len(s)) => path = Some(String::from_utf8_lossy(s).to_string()),
            (3, PbValue::Varint(n)) => size = Some(n),
            _ => {}
        }
    }
    assert_eq!(path.as_deref(), Some("/assets/a.png"));
    assert_eq!(size, Some(73));

    // 缺省 id(0 / "")不占字段 —— 实测的资产写调用就是这个形态。
    let ack0 = encode_write_success(0, "", "/assets/a.png", 1);
    let ecm0 = Reader::new(&ack0)
        .find_map(|(f, v)| match (f, v) {
            (2, PbValue::Len(s)) => Some(s),
            _ => None,
        })
        .unwrap();
    assert!(
        !Reader::new(ecm0).any(|(f, _)| f == 1 || f == 15),
        "缺省 id 不该出现在线上"
    );
}

/// 读盘回执:图片走 `data`(field 5,bytes),file_size 在 field 4。
#[test]
fn 读盘回执的字段号对齐_schema() {
    let reply = encode_read_success_data(7, "e2", "/assets/a.png", b"\x89PNG");
    let ecm = Reader::new(&reply)
        .find_map(|(f, v)| match (f, v) {
            (2, PbValue::Len(s)) => Some(s),
            _ => None,
        })
        .expect("顶层必须有 field 2");
    let mut seen_id = None;
    let mut rr = None;
    for (f, v) in Reader::new(ecm) {
        match (f, v) {
            (1, PbValue::Varint(n)) => seen_id = Some(n),
            (7, PbValue::Len(s)) => rr = Some(s),
            _ => {}
        }
    }
    assert_eq!(seen_id, Some(7));
    let rs = Reader::new(rr.expect("read_result 在 field 7"))
        .find_map(|(f, v)| match (f, v) {
            (1, PbValue::Len(s)) => Some(s),
            _ => None,
        })
        .expect("success 在 field 1");
    let mut path = None;
    let mut size = None;
    let mut data = None;
    for (f, v) in Reader::new(rs) {
        match (f, v) {
            (1, PbValue::Len(s)) => path = Some(String::from_utf8_lossy(s).to_string()),
            (4, PbValue::Varint(n)) => size = Some(n),
            (5, PbValue::Len(s)) => data = Some(s.to_vec()),
            _ => {}
        }
    }
    assert_eq!(path.as_deref(), Some("/assets/a.png"));
    assert_eq!(size, Some(4));
    assert_eq!(
        data.as_deref(),
        Some(&b"\x89PNG"[..]),
        "图片字节走 field 5(data)"
    );
}

/// 回执里 `exec_client_message` 的 `(id, exec_id, 结果字段号, 结果体)`。
fn exec_result(frame: &[u8]) -> (Option<u64>, Option<String>, u32, Vec<u8>) {
    let ecm = Reader::new(frame)
        .find_map(|(f, v)| match (f, v) {
            (2, PbValue::Len(s)) => Some(s),
            _ => None,
        })
        .expect("顶层必须有 field 2");
    let (mut id, mut exec_id, mut body) = (None, None, None);
    for (f, v) in Reader::new(ecm) {
        match (f, v) {
            (1, PbValue::Varint(n)) => id = Some(n),
            (15, PbValue::Len(s)) => exec_id = Some(String::from_utf8_lossy(s).to_string()),
            (f, PbValue::Len(s)) => body = Some((f, s.to_vec())),
            _ => {}
        }
    }
    let (field, body) = body.expect("要有结果体");
    (id, exec_id, field, body)
}

fn fields(b: &[u8]) -> Vec<(u32, Vec<u8>, u64)> {
    Reader::new(b)
        .map(|(f, v)| match v {
            PbValue::Len(s) => (f, s.to_vec(), 0),
            PbValue::Varint(n) => (f, Vec::new(), n),
            _ => (f, Vec::new(), 0),
        })
        .collect()
}

/// 服务端暂存文件(agent-tools/…)按文本回:`read_success{1:path, 2:content, 3:total_lines, 4:file_size}`
/// (cursor-agent `agent.v1.ReadSuccess`:content 与 data 同属 oneof output,文本走 content)。
#[test]
fn 文本读回执走_content_并带行数与字节数() {
    let text = "第一行\nsecond\n";
    let reply = encode_read_success_text(9, "e9", "/home/alex/.cursor/projects/p/agent-tools/1.txt", text);
    let (id, exec_id, field, rr) = exec_result(&reply);
    assert_eq!((id, exec_id.as_deref(), field), (Some(9), Some("e9"), 7), "read_result 在 field 7,编号原样带回");
    let rs = fields(&rr).into_iter().find(|(f, _, _)| *f == 1).expect("success 在 field 1").1;
    let got = fields(&rs);
    let find = |n: u32| got.iter().find(|(f, _, _)| *f == n).cloned();
    assert_eq!(find(1).unwrap().1, b"/home/alex/.cursor/projects/p/agent-tools/1.txt");
    assert_eq!(find(2).unwrap().1, text.as_bytes(), "正文在 content(field 2)");
    assert_eq!(find(3).unwrap().2, 2, "total_lines:末尾换行不算多一行");
    assert_eq!(find(4).unwrap().2, text.len() as u64, "file_size 按字节");
    assert!(find(5).is_none(), "文本不走 data");
    // 空文件:0 行、0 字节,content 照样在场(空串)。
    let (_, _, _, rr) = exec_result(&encode_read_success_text(1, "", "/p", ""));
    let rs = fields(&rr).into_iter().find(|(f, _, _)| *f == 1).unwrap().1;
    assert!(fields(&rs).iter().any(|(f, _, _)| *f == 2), "空文件的 content 也要在场");
}

/// 暂存写入存不进内存:回 `write_result.error{1:path, 2:error}`(field 5),不能谎报成功 ——
/// 否则服务端以为存好了,模型随后读落空(Kimi 评审)。
#[test]
fn 写失败回执走_error_分支() {
    let ack = encode_write_error(3, "e3", "/p/agent-tools/1.txt", "too large");
    let (id, exec_id, field, wr) = exec_result(&ack);
    assert_eq!((id, exec_id.as_deref(), field), (Some(3), Some("e3"), 3), "write_result 在 field 3");
    let got = fields(&wr);
    assert!(got.iter().all(|(f, _, _)| *f == 5), "只有 error 分支(field 5),不能带 success");
    let err = fields(&got[0].1);
    assert_eq!(err[0], (1, b"/p/agent-tools/1.txt".to_vec(), 0));
    assert_eq!(err[1], (2, b"too large".to_vec(), 0));
}
