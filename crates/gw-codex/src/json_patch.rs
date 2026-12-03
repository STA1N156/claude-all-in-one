//! 保持原文的 JSON 字符串补丁器。

use thiserror::Error;

use crate::vendor::responses_metadata::to_ascii_json_string;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StringKind {
    Key,
    Value,
}

#[derive(Debug, Error)]
#[error("JSON 原文补丁失败，偏移 {offset}：{message}")]
pub(crate) struct JsonPatchError {
    offset: usize,
    message: String,
}

struct Patch {
    start: usize,
    end: usize,
    replacement: String,
}

/// 遍历全部 JSON token，只替换回调指定的对象键或字符串值。
pub(crate) fn patch_json_strings(
    input: &str,
    ascii_replacements: bool,
    replace: impl FnMut(&[String], &str, StringKind) -> Option<String>,
) -> Result<String, JsonPatchError> {
    let mut scanner = Scanner {
        input,
        offset: 0,
        ascii_replacements,
        replace,
        patches: Vec::new(),
    };
    let mut path = Vec::new();
    scanner.scan_value(&mut path)?;
    scanner.skip_whitespace();
    if scanner.offset != input.len() {
        return scanner.error("根值之后存在多余内容");
    }

    let mut output = String::with_capacity(input.len());
    let mut copied_until = 0;
    for patch in scanner.patches {
        output.push_str(&input[copied_until..patch.start]);
        output.push_str(&patch.replacement);
        copied_until = patch.end;
    }
    output.push_str(&input[copied_until..]);
    Ok(output)
}

struct Scanner<'a, F> {
    input: &'a str,
    offset: usize,
    ascii_replacements: bool,
    replace: F,
    patches: Vec<Patch>,
}

impl<'a, F> Scanner<'a, F>
where
    F: FnMut(&[String], &str, StringKind) -> Option<String>,
{
    fn scan_value(&mut self, path: &mut Vec<String>) -> Result<(), JsonPatchError> {
        self.skip_whitespace();
        match self.peek_byte() {
            Some(b'"') => {
                let (start, end, value) = self.scan_string()?;
                if let Some(replacement) = (self.replace)(path, &value, StringKind::Value) {
                    self.add_patch(start, end, &replacement)?;
                }
                Ok(())
            }
            Some(b'{') => self.scan_object(path),
            Some(b'[') => self.scan_array(path),
            Some(_) => self.scan_primitive(),
            None => self.error("缺少 JSON 值"),
        }
    }

    fn scan_object(&mut self, path: &mut Vec<String>) -> Result<(), JsonPatchError> {
        self.offset += 1;
        self.skip_whitespace();
        if self.consume_byte(b'}') {
            return Ok(());
        }
        loop {
            self.skip_whitespace();
            if self.peek_byte() != Some(b'"') {
                return self.error("对象键必须是字符串");
            }
            let (start, end, key) = self.scan_string()?;
            path.push(key.clone());
            if let Some(replacement) = (self.replace)(path, &key, StringKind::Key) {
                self.add_patch(start, end, &replacement)?;
            }
            self.skip_whitespace();
            self.expect_byte(b':')?;
            self.scan_value(path)?;
            path.pop();
            self.skip_whitespace();
            if self.consume_byte(b'}') {
                return Ok(());
            }
            self.expect_byte(b',')?;
        }
    }

    fn scan_array(&mut self, path: &mut Vec<String>) -> Result<(), JsonPatchError> {
        self.offset += 1;
        self.skip_whitespace();
        if self.consume_byte(b']') {
            return Ok(());
        }
        let mut index = 0_usize;
        loop {
            path.push(index.to_string());
            self.scan_value(path)?;
            path.pop();
            index += 1;
            self.skip_whitespace();
            if self.consume_byte(b']') {
                return Ok(());
            }
            self.expect_byte(b',')?;
        }
    }

    fn scan_primitive(&mut self) -> Result<(), JsonPatchError> {
        let start = self.offset;
        while let Some(byte) = self.peek_byte() {
            if byte.is_ascii_whitespace() || matches!(byte, b',' | b']' | b'}') {
                break;
            }
            self.offset += 1;
        }
        if self.offset == start {
            return self.error("缺少 JSON 原始值");
        }
        let raw = &self.input[start..self.offset];
        if !matches!(raw, "true" | "false" | "null")
            && serde_json::from_str::<serde_json::Number>(raw).is_err()
        {
            return self.error("无效的 JSON 原始值");
        }
        Ok(())
    }

    fn scan_string(&mut self) -> Result<(usize, usize, String), JsonPatchError> {
        let start = self.offset;
        self.expect_byte(b'"')?;
        while let Some(byte) = self.peek_byte() {
            match byte {
                b'"' => {
                    self.offset += 1;
                    let raw = &self.input[start..self.offset];
                    let value = serde_json::from_str(raw).map_err(|error| JsonPatchError {
                        offset: start,
                        message: error.to_string(),
                    })?;
                    return Ok((start, self.offset, value));
                }
                b'\\' => {
                    self.offset += 1;
                    if self.peek_byte().is_none() {
                        return self.error("字符串以未完成的转义结尾");
                    }
                    self.offset += 1;
                }
                0x00..=0x1f => return self.error("字符串包含未转义控制字符"),
                _ => {
                    let ch = self.input[self.offset..]
                        .chars()
                        .next()
                        .expect("偏移位于有效 UTF-8 字符边界");
                    self.offset += ch.len_utf8();
                }
            }
        }
        self.error("字符串缺少结束引号")
    }

    fn add_patch(
        &mut self,
        start: usize,
        end: usize,
        replacement: &str,
    ) -> Result<(), JsonPatchError> {
        let replacement = if self.ascii_replacements {
            to_ascii_json_string(replacement)
        } else {
            serde_json::to_string(replacement)
        }
        .map_err(|error| JsonPatchError {
            offset: start,
            message: error.to_string(),
        })?;
        self.patches.push(Patch {
            start,
            end,
            replacement,
        });
        Ok(())
    }

    fn skip_whitespace(&mut self) {
        while self
            .peek_byte()
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.offset += 1;
        }
    }

    fn peek_byte(&self) -> Option<u8> {
        self.input.as_bytes().get(self.offset).copied()
    }

    fn consume_byte(&mut self, expected: u8) -> bool {
        if self.peek_byte() == Some(expected) {
            self.offset += 1;
            true
        } else {
            false
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), JsonPatchError> {
        if self.consume_byte(expected) {
            Ok(())
        } else {
            self.error(&format!("需要字符 {}", char::from(expected)))
        }
    }

    fn error<T>(&self, message: &str) -> Result<T, JsonPatchError> {
        Err(JsonPatchError {
            offset: self.offset,
            message: message.to_owned(),
        })
    }
}
