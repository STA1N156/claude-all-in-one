//! 保序的 JSON 原文对象。
//!
//! 本工作区的 serde_json 没开 `preserve_order`(开了会改动所有 crate 里 `Value` 的键序),
//! `Value` 重新序列化一律按**字母序**输出。真 Codex 的报文顶层按结构体声明顺序排、嵌套值是它
//! 自己序列化出来的原文,按字母序重排就是一处一眼可辨的形态破绽(2026-11-19 发现 WS 帧
//! 顶层以 `client_metadata,…,type` 打头)。
//!
//! 这里只解析一层:成员按出现顺序存,值保留客户端原文([`RawValue`]),改哪个键只换哪个键
//! 的原文,其余字节原样带出去;顶层要按哪种结构体顺序排由调用方用 [`RawObject::reorder`] 指定。

use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::value::RawValue;

/// 一层保序对象:键 → 值原文。
#[derive(Debug, Clone, Default)]
pub(crate) struct RawObject {
    members: Vec<(String, Box<RawValue>)>,
}

impl RawObject {
    /// 解析一个 JSON object;不是 object 时报错。重复键与 serde_json 一致取最后一个值,位置留在第一次出现处。
    pub(crate) fn parse(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    pub(crate) fn get(&self, key: &str) -> Option<&RawValue> {
        self.members
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_ref())
    }

    /// 取字符串值(值不是字符串时为 None)。
    pub(crate) fn get_str(&self, key: &str) -> Option<String> {
        self.get(key)
            .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
    }

    /// 已有该键就原位替换,没有就追加到末尾。
    pub(crate) fn set_raw(&mut self, key: &str, value: Box<RawValue>) {
        match self.members.iter_mut().find(|(name, _)| name == key) {
            Some(slot) => slot.1 = value,
            None => self.members.push((key.to_owned(), value)),
        }
    }

    pub(crate) fn set<T: Serialize + ?Sized>(
        &mut self,
        key: &str,
        value: &T,
    ) -> Result<(), serde_json::Error> {
        self.set_raw(key, serde_json::value::to_raw_value(value)?);
        Ok(())
    }

    /// 删除该键,其余成员相对顺序不变。
    pub(crate) fn remove(&mut self, key: &str) -> Option<Box<RawValue>> {
        let index = self.members.iter().position(|(name, _)| name == key)?;
        Some(self.members.remove(index).1)
    }

    /// 稳定重排:`leading` 里出现的键按其顺序打头,`trailing` 里的键按其顺序收尾,
    /// 其余键保持原相对顺序夹在中间。
    pub(crate) fn reorder(&mut self, leading: &[&str], trailing: &[&str]) {
        let rank = |name: &str| -> (u8, usize) {
            if let Some(i) = leading.iter().position(|key| *key == name) {
                (0, i)
            } else if let Some(i) = trailing.iter().position(|key| *key == name) {
                (2, i)
            } else {
                (1, 0)
            }
        };
        // sort_by_key 是稳定排序:中间那一档同为 (1, 0),保持原相对顺序。
        self.members.sort_by_key(|(name, _)| rank(name));
    }

    /// 随机打乱成员顺序(真 Codex 的 `client_metadata` 是 `HashMap`,每个请求的键序本来就随机)。
    pub(crate) fn shuffle(&mut self) {
        let mut state = random_seed() | 1;
        for i in (1..self.members.len()).rev() {
            // xorshift64*:打乱几个键用,不需要密码学强度。
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let j = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) % (i as u64 + 1)) as usize;
            self.members.swap(i, j);
        }
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &str> {
        self.members.iter().map(|(name, _)| name.as_str())
    }

    /// 紧凑输出(与真 Codex 的 `serde_json::to_string` 一致:无空白)。
    pub(crate) fn to_json(&self) -> String {
        serde_json::to_string(self).expect("键是字符串、值是合法 JSON 原文,序列化不会失败")
    }
}

/// 把一个 JSON 数组原文拆成元素原文;不是数组时报错。
pub(crate) fn raw_array(raw: &RawValue) -> Result<Vec<Box<RawValue>>, serde_json::Error> {
    serde_json::from_str(raw.get())
}

fn random_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    // RandomState 每次新建都带进程级随机密钥,够当打乱用的种子。
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(nanos);
    hasher.finish()
}

impl Serialize for RawObject {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.members.len()))?;
        for (name, value) in &self.members {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for RawObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MembersVisitor;

        impl<'de> Visitor<'de> for MembersVisitor {
            type Value = RawObject;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<RawObject, A::Error> {
                let mut object = RawObject::default();
                while let Some((name, value)) = access.next_entry::<String, Box<RawValue>>()? {
                    object.set_raw(&name, value);
                }
                Ok(object)
            }
        }

        deserializer.deserialize_map(MembersVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_keeps_order_and_nested_bytes() {
        let text = r#"{"z":1,"a":{"y":2,"b":[3, 4]},"m":0.123456789012345678901234567890}"#;
        let object = RawObject::parse(text).unwrap();
        assert_eq!(object.keys().collect::<Vec<_>>(), vec!["z", "a", "m"]);
        // 嵌套对象的键序、数组里的空格、超长小数都保留原文。
        assert_eq!(
            object.to_json(),
            r#"{"z":1,"a":{"y":2,"b":[3, 4]},"m":0.123456789012345678901234567890}"#
        );
    }

    #[test]
    fn set_replaces_in_place_and_remove_keeps_order() {
        let mut object = RawObject::parse(r#"{"a":1,"b":2,"c":3}"#).unwrap();
        object.set("b", "x").unwrap();
        object.set("d", &false).unwrap();
        object.remove("a");
        assert_eq!(object.to_json(), r#"{"b":"x","c":3,"d":false}"#);
        assert_eq!(object.get_str("b").as_deref(), Some("x"));
        assert_eq!(object.get_str("c"), None);
    }

    #[test]
    fn reorder_puts_known_keys_in_struct_order() {
        let mut object =
            RawObject::parse(r#"{"client_metadata":{},"input":[],"extra":1,"type":"t","model":"m","other":2}"#)
                .unwrap();
        object.reorder(&["type", "model", "stream", "input"], &["client_metadata"]);
        assert_eq!(
            object.keys().collect::<Vec<_>>(),
            vec!["type", "model", "input", "extra", "other", "client_metadata"]
        );
    }

    #[test]
    fn duplicate_key_takes_last_value_at_first_position() {
        let object = RawObject::parse(r#"{"a":1,"b":2,"a":3}"#).unwrap();
        assert_eq!(object.to_json(), r#"{"a":3,"b":2}"#);
    }

    #[test]
    fn shuffle_is_a_permutation_and_varies() {
        let text = r#"{"k0":0,"k1":1,"k2":2,"k3":3,"k4":4,"k5":5,"k6":6,"k7":7}"#;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..20 {
            let mut object = RawObject::parse(text).unwrap();
            object.shuffle();
            let mut keys: Vec<String> = object.keys().map(str::to_owned).collect();
            seen.insert(keys.join(","));
            keys.sort();
            assert_eq!(keys.join(","), "k0,k1,k2,k3,k4,k5,k6,k7");
        }
        assert!(seen.len() > 1, "20 次打乱应出现不同顺序");
    }

    #[test]
    fn non_object_is_rejected() {
        assert!(RawObject::parse("[1,2]").is_err());
        assert!(RawObject::parse(r#""s""#).is_err());
    }

    #[test]
    fn raw_array_splits_elements_verbatim() {
        let object = RawObject::parse(r#"{"input":[{"type":"message","role":"user"}, {"b":1,"a":2}]}"#).unwrap();
        let items = raw_array(object.get("input").unwrap()).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].get(), r#"{"b":1,"a":2}"#);
    }
}
