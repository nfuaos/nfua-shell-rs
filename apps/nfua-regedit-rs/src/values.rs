//! Typed values of the Registry Editor and their classic regedit faces.
//!
//! Pure-Rust GVariant model, text parser/formatter, binary codec (for GVDB and
//! `ca.desrt.dconf.Writer::Change`), `zbus::zvariant` bridge (for `org.xfce.Xfconf`),
//! and JSON mapping (for shell app options).

use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::fmt;

/// Error returned when a value text or GVariant representation is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadValue(pub String);

impl fmt::Display for BadValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadValue {}

/// Integer type bounds `(min, max)` keyed by GVariant signature character.
pub fn int_bounds(sig: &str) -> Option<(i128, i128)> {
    match sig {
        "i" => Some((i32::MIN as i128, i32::MAX as i128)),
        "u" => Some((0, u32::MAX as i128)),
        "n" => Some((i16::MIN as i128, i16::MAX as i128)),
        "q" => Some((0, u16::MAX as i128)),
        "y" => Some((0, u8::MAX as i128)),
        "x" => Some((i64::MIN as i128, i64::MAX as i128)),
        "t" => Some((0, u64::MAX as i128)),
        _ => None,
    }
}

pub fn is_int_sig(sig: &str) -> bool {
    matches!(sig, "i" | "u" | "n" | "q" | "y" | "x" | "t")
}

pub fn is_dword_sig(sig: &str) -> bool {
    matches!(sig, "i" | "u" | "n" | "q" | "y" | "b")
}

pub fn is_qword_sig(sig: &str) -> bool {
    matches!(sig, "x" | "t")
}

/// Edit dialog kind corresponding to a value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    String,
    Double,
    Bool,
    Dword,
    Qword,
    Multi,
    GVariant,
}

/// A GVariant value supporting all desktop settings types.
#[derive(Debug, Clone)]
pub enum GVal {
    Bool(bool),
    Byte(u8),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    Double(f64),
    Str(String),
    ObjectPath(String),
    Signature(String),
    Variant(Box<GVal>),
    Maybe {
        elem_sig: String,
        value: Option<Box<GVal>>,
    },
    Array {
        elem_sig: String,
        items: Vec<GVal>,
    },
    Tuple(Vec<GVal>),
    DictEntry(Box<GVal>, Box<GVal>),
}

impl PartialEq for GVal {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Byte(a), Self::Byte(b)) => a == b,
            (Self::Int16(a), Self::Int16(b)) => a == b,
            (Self::Uint16(a), Self::Uint16(b)) => a == b,
            (Self::Int32(a), Self::Int32(b)) => a == b,
            (Self::Uint32(a), Self::Uint32(b)) => a == b,
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::Uint64(a), Self::Uint64(b)) => a == b,
            (Self::Double(a), Self::Double(b)) => a.to_bits() == b.to_bits() || (*a == *b),
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::ObjectPath(a), Self::ObjectPath(b)) => a == b,
            (Self::Signature(a), Self::Signature(b)) => a == b,
            (Self::Variant(a), Self::Variant(b)) => a == b,
            (
                Self::Maybe {
                    elem_sig: sa,
                    value: va,
                },
                Self::Maybe {
                    elem_sig: sb,
                    value: vb,
                },
            ) => sa == sb && va == vb,
            (
                Self::Array {
                    elem_sig: sa,
                    items: ia,
                },
                Self::Array {
                    elem_sig: sb,
                    items: ib,
                },
            ) => sa == sb && ia == ib,
            (Self::Tuple(a), Self::Tuple(b)) => a == b,
            (Self::DictEntry(ka, va), Self::DictEntry(kb, vb)) => ka == kb && va == vb,
            _ => false,
        }
    }
}

impl Eq for GVal {}

impl GVal {
    /// Return the GVariant type signature string.
    pub fn sig(&self) -> String {
        match self {
            Self::Bool(_) => "b".into(),
            Self::Byte(_) => "y".into(),
            Self::Int16(_) => "n".into(),
            Self::Uint16(_) => "q".into(),
            Self::Int32(_) => "i".into(),
            Self::Uint32(_) => "u".into(),
            Self::Int64(_) => "x".into(),
            Self::Uint64(_) => "t".into(),
            Self::Double(_) => "d".into(),
            Self::Str(_) => "s".into(),
            Self::ObjectPath(_) => "o".into(),
            Self::Signature(_) => "g".into(),
            Self::Variant(_) => "v".into(),
            Self::Maybe { elem_sig, .. } => format!("m{elem_sig}"),
            Self::Array { elem_sig, .. } => format!("a{elem_sig}"),
            Self::Tuple(elems) => {
                let mut s = String::from("(");
                for e in elems {
                    s.push_str(&e.sig());
                }
                s.push(')');
                s
            }
            Self::DictEntry(k, v) => format!("{{{}{}}}", k.sig(), v.sig()),
        }
    }

    /// Format as GLib `GVariant.print_(False)` text.
    pub fn print_text(&self) -> String {
        match self {
            Self::Bool(b) => if *b { "true" } else { "false" }.into(),
            Self::Byte(n) => format!("0x{n:02x}"),
            Self::Int16(n) => n.to_string(),
            Self::Uint16(n) => n.to_string(),
            Self::Int32(n) => n.to_string(),
            Self::Uint32(n) => n.to_string(),
            Self::Int64(n) => n.to_string(),
            Self::Uint64(n) => n.to_string(),
            Self::Double(d) => format_gvariant_double(*d),
            Self::Str(s) => format_gvariant_string(s),
            Self::ObjectPath(s) => format_gvariant_string(s),
            Self::Signature(s) => format_gvariant_string(s),
            Self::Variant(inner) => format!("<{}>", inner.print_text()),
            Self::Maybe { value: None, .. } => "nothing".into(),
            Self::Maybe {
                value: Some(inner), ..
            } => format!("just {}", inner.print_text()),
            Self::Array { elem_sig, items } => {
                if elem_sig.starts_with('{') {
                    let parts: Vec<String> = items
                        .iter()
                        .map(|it| match it {
                            Self::DictEntry(k, v) => {
                                format!("{}: {}", k.print_text(), v.print_text())
                            }
                            other => other.print_text(),
                        })
                        .collect();
                    format!("{{{}}}", parts.join(", "))
                } else {
                    let parts: Vec<String> = items.iter().map(Self::print_text).collect();
                    format!("[{}]", parts.join(", "))
                }
            }
            Self::Tuple(elems) => {
                if elems.len() == 1 {
                    format!("({},)", elems[0].print_text())
                } else {
                    let parts: Vec<String> = elems.iter().map(Self::print_text).collect();
                    format!("({})", parts.join(", "))
                }
            }
            Self::DictEntry(k, v) => format!("{{{}, {}}}", k.print_text(), v.print_text()),
        }
    }

    /// Format a single element as a line in the Multi-String edit box or Data column.
    pub fn item_text(&self) -> String {
        match self {
            Self::Str(s) | Self::ObjectPath(s) | Self::Signature(s) => s.clone(),
            Self::Bool(b) => if *b { "true" } else { "false" }.into(),
            Self::Double(d) => format_plain_double(*d),
            Self::Byte(n) => n.to_string(),
            Self::Int16(n) => n.to_string(),
            Self::Uint16(n) => n.to_string(),
            Self::Int32(n) => n.to_string(),
            Self::Uint32(n) => n.to_string(),
            Self::Int64(n) => n.to_string(),
            Self::Uint64(n) => n.to_string(),
            Self::Variant(inner) => inner.item_text(),
            other => other.print_text(),
        }
    }

    /// Convert to a JSON value (for shell app `--set` arguments).
    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Bool(b) => JsonValue::Bool(*b),
            Self::Byte(n) => JsonValue::from(*n),
            Self::Int16(n) => JsonValue::from(*n),
            Self::Uint16(n) => JsonValue::from(*n),
            Self::Int32(n) => JsonValue::from(*n),
            Self::Uint32(n) => JsonValue::from(*n),
            Self::Int64(n) => JsonValue::from(*n),
            Self::Uint64(n) => JsonValue::from(*n),
            Self::Double(d) => serde_json::Number::from_f64(*d)
                .map(JsonValue::Number)
                .unwrap_or(JsonValue::Null),
            Self::Str(s) | Self::ObjectPath(s) | Self::Signature(s) => JsonValue::String(s.clone()),
            Self::Variant(inner) => inner.to_json(),
            Self::Array { items, .. } => {
                JsonValue::Array(items.iter().map(Self::to_json).collect())
            }
            Self::Tuple(elems) => JsonValue::Array(elems.iter().map(Self::to_json).collect()),
            Self::Maybe { value: None, .. } => JsonValue::Null,
            Self::Maybe {
                value: Some(inner), ..
            } => inner.to_json(),
            Self::DictEntry(k, v) => JsonValue::Array(vec![k.to_json(), v.to_json()]),
        }
    }

    /// Convert to an integer for DWORD/QWORD display & editing.
    pub fn as_i128(&self) -> Option<i128> {
        match self {
            Self::Bool(b) => Some(if *b { 1 } else { 0 }),
            Self::Byte(n) => Some(*n as i128),
            Self::Int16(n) => Some(*n as i128),
            Self::Uint16(n) => Some(*n as i128),
            Self::Int32(n) => Some(*n as i128),
            Self::Uint32(n) => Some(*n as i128),
            Self::Int64(n) => Some(*n as i128),
            Self::Uint64(n) => Some(*n as i128),
            _ => None,
        }
    }

    /// Build a GVal from an integer and signature.
    pub fn from_int_sig(sig: &str, n: i128) -> Result<Self, BadValue> {
        match sig {
            "y" => u8::try_from(n)
                .map(Self::Byte)
                .map_err(|_| BadValue("Value out of byte range (0..255).".into())),
            "n" => i16::try_from(n)
                .map(Self::Int16)
                .map_err(|_| BadValue("Value out of int16 range.".into())),
            "q" => u16::try_from(n)
                .map(Self::Uint16)
                .map_err(|_| BadValue("Value out of uint16 range.".into())),
            "i" => i32::try_from(n)
                .map(Self::Int32)
                .map_err(|_| BadValue("Value out of int32 range.".into())),
            "u" => u32::try_from(n)
                .map(Self::Uint32)
                .map_err(|_| BadValue("Value out of uint32 range.".into())),
            "x" => i64::try_from(n)
                .map(Self::Int64)
                .map_err(|_| BadValue("Value out of int64 range.".into())),
            "t" => u64::try_from(n)
                .map(Self::Uint64)
                .map_err(|_| BadValue("Value out of uint64 range.".into())),
            _ => Err(BadValue(format!("Not an integer type: {sig}"))),
        }
    }

    /// Convert from `zbus::zvariant::Value`.
    pub fn from_zvariant(val: &zbus::zvariant::Value<'_>) -> Result<Self, BadValue> {
        use zbus::zvariant::Value as ZV;
        match val {
            ZV::Bool(b) => Ok(Self::Bool(*b)),
            ZV::U8(n) => Ok(Self::Byte(*n)),
            ZV::I16(n) => Ok(Self::Int16(*n)),
            ZV::U16(n) => Ok(Self::Uint16(*n)),
            ZV::I32(n) => Ok(Self::Int32(*n)),
            ZV::U32(n) => Ok(Self::Uint32(*n)),
            ZV::I64(n) => Ok(Self::Int64(*n)),
            ZV::U64(n) => Ok(Self::Uint64(*n)),
            ZV::F64(d) => Ok(Self::Double(*d)),
            ZV::Str(s) => Ok(Self::Str(s.as_str().to_string())),
            ZV::ObjectPath(p) => Ok(Self::ObjectPath(p.as_str().to_string())),
            ZV::Signature(s) => Ok(Self::Signature(s.to_string())),
            ZV::Value(inner) => Ok(Self::Variant(Box::new(Self::from_zvariant(inner)?))),
            ZV::Array(arr) => {
                let elem_sig = arr.element_signature().to_string();
                let mut items = Vec::with_capacity(arr.len());
                for it in arr.iter() {
                    if elem_sig == "v" {
                        // In zbus/D-Bus, items of `av` are already Value::Value or unwrapped;
                        // ensure each item is wrapped as Variant so sig is `av`.
                        match it {
                            ZV::Value(inner) => {
                                items.push(Self::Variant(Box::new(Self::from_zvariant(inner)?)));
                            }
                            other => {
                                items.push(Self::Variant(Box::new(Self::from_zvariant(other)?)));
                            }
                        }
                    } else {
                        items.push(Self::from_zvariant(it)?);
                    }
                }
                Ok(Self::Array { elem_sig, items })
            }
            ZV::Structure(st) => {
                let mut elems = Vec::new();
                for f in st.fields() {
                    elems.push(Self::from_zvariant(f)?);
                }
                Ok(Self::Tuple(elems))
            }
            ZV::Dict(dict) => {
                let sig_str = dict.signature().to_string();
                let elem_sig = sig_str.strip_prefix('a').unwrap_or("{sv}").to_string();
                let mut items = Vec::new();
                for (k, v) in dict.iter() {
                    items.push(Self::DictEntry(
                        Box::new(Self::from_zvariant(k)?),
                        Box::new(Self::from_zvariant(v)?),
                    ));
                }
                Ok(Self::Array { elem_sig, items })
            }
            ZV::Fd(_) => Err(BadValue("File descriptor values are not supported.".into())),
        }
    }

    /// Convert to `zbus::zvariant::OwnedValue` for D-Bus calls (e.g. `org.xfce.Xfconf::SetProperty`).
    pub fn to_owned_zvariant(&self) -> Result<zbus::zvariant::OwnedValue, BadValue> {
        use zbus::zvariant::{Array, OwnedValue, Signature, StructureBuilder, Value as ZV};
        let v: ZV<'static> = match self {
            Self::Bool(b) => ZV::Bool(*b),
            Self::Byte(n) => ZV::U8(*n),
            Self::Int16(n) => ZV::I16(*n),
            Self::Uint16(n) => ZV::U16(*n),
            Self::Int32(n) => ZV::I32(*n),
            Self::Uint32(n) => ZV::U32(*n),
            Self::Int64(n) => ZV::I64(*n),
            Self::Uint64(n) => ZV::U64(*n),
            Self::Double(d) => ZV::F64(*d),
            Self::Str(s) => ZV::from(s.clone()),
            Self::ObjectPath(s) => {
                let p = zbus::zvariant::OwnedObjectPath::try_from(s.clone())
                    .map_err(|e| BadValue(format!("Invalid object path: {e}")))?;
                ZV::from(p)
            }
            Self::Signature(s) => {
                let sig = Signature::try_from(s.as_str())
                    .map_err(|e| BadValue(format!("Invalid signature: {e}")))?;
                ZV::Signature(sig)
            }
            Self::Variant(inner) => {
                let ov = inner.to_owned_zvariant()?;
                return Ok(ov);
            }
            Self::Array { elem_sig, items } => {
                let esig = Signature::try_from(elem_sig.as_str())
                    .map_err(|e| BadValue(format!("Invalid array element signature: {e}")))?;
                let mut arr = Array::new(&esig);
                for it in items {
                    let elem_ov = match it {
                        Self::Variant(inner) if elem_sig == "v" => {
                            let inner_v: ZV<'static> = inner.to_owned_zvariant()?.into();
                            ZV::Value(Box::new(inner_v))
                        }
                        other => other.to_owned_zvariant()?.into(),
                    };
                    arr.append(elem_ov)
                        .map_err(|e| BadValue(format!("Array append error: {e}")))?;
                }
                ZV::Array(arr)
            }
            Self::Tuple(elems) => {
                let mut b = StructureBuilder::new();
                for e in elems {
                    let ev: ZV<'static> = e.to_owned_zvariant()?.into();
                    b.push_value(ev);
                }
                let st = b
                    .build()
                    .map_err(|e| BadValue(format!("Tuple build error: {e}")))?;
                ZV::Structure(st)
            }
            Self::Maybe { .. } | Self::DictEntry(_, _) => {
                return Err(BadValue(format!(
                    "GVariant type {} cannot be sent directly over D-Bus.",
                    self.sig()
                )));
            }
        };
        OwnedValue::try_from(v).map_err(|e| BadValue(format!("zvariant conversion error: {e}")))
    }
}

/// A typed registry value: either a GVariant (xfconf, dconf, typed app options) or raw JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Val {
    GVariant(GVal),
    Json(JsonValue),
}

impl Val {
    pub fn of_gval(g: GVal) -> Self {
        Self::GVariant(g)
    }

    /// Map a shell app JSON value to a GVariant where an exact type fits, else `Val::Json`.
    pub fn of_json(v: &JsonValue) -> Self {
        match v {
            JsonValue::Bool(b) => Self::GVariant(GVal::Bool(*b)),
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    if i >= i32::MIN as i64 && i <= i32::MAX as i64 {
                        return Self::GVariant(GVal::Int32(i as i32));
                    }
                    return Self::GVariant(GVal::Int64(i));
                }
                if let Some(u) = n.as_u64() {
                    if u <= i32::MAX as u64 {
                        return Self::GVariant(GVal::Int32(u as i32));
                    }
                    if u <= i64::MAX as u64 {
                        return Self::GVariant(GVal::Int64(u as i64));
                    }
                }
                if let Some(f) = n.as_f64() {
                    return Self::GVariant(GVal::Double(f));
                }
                Self::Json(v.clone())
            }
            JsonValue::String(s) => Self::GVariant(GVal::Str(s.clone())),
            JsonValue::Array(arr) if arr.iter().all(|x| x.is_string()) => {
                let items = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(|s| GVal::Str(s.to_string())))
                    .collect();
                Self::GVariant(GVal::Array {
                    elem_sig: "s".into(),
                    items,
                })
            }
            _ => Self::Json(v.clone()),
        }
    }

    pub fn sig(&self) -> String {
        match self {
            Self::GVariant(g) => g.sig(),
            Self::Json(_) => "json".into(),
        }
    }

    pub fn json_value(&self) -> JsonValue {
        match self {
            Self::Json(v) => v.clone(),
            Self::GVariant(g) => g.to_json(),
        }
    }

    /// Array elements (for `av`, unwrapped inner values).
    pub fn items(&self) -> Vec<&GVal> {
        match self {
            Self::GVariant(GVal::Array { elem_sig, items }) => {
                if elem_sig == "v" {
                    items
                        .iter()
                        .map(|it| match it {
                            GVal::Variant(inner) => inner.as_ref(),
                            other => other,
                        })
                        .collect()
                } else {
                    items.iter().collect()
                }
            }
            _ => Vec::new(),
        }
    }

    /// Element type signature if homogeneous array (`""` for mixed, `"s"` for empty `av`).
    pub fn item_sig(&self) -> String {
        match self {
            Self::GVariant(GVal::Array { elem_sig, items }) => {
                if elem_sig == "s" {
                    return "s".into();
                }
                if elem_sig == "v" {
                    if items.is_empty() {
                        return "s".into();
                    }
                    let mut first: Option<String> = None;
                    for it in items {
                        let s = match it {
                            GVal::Variant(inner) => inner.sig(),
                            other => other.sig(),
                        };
                        match &first {
                            None => first = Some(s),
                            Some(f) if *f != s => return String::new(),
                            _ => {}
                        }
                    }
                    return first.unwrap_or_else(|| "s".into());
                }
                elem_sig.clone()
            }
            _ => String::new(),
        }
    }

    pub fn is_multi(&self) -> bool {
        let s = self.sig();
        if s == "as" || s == "av" {
            return true;
        }
        if let Some(rest) = s.strip_prefix('a') {
            return is_int_sig(rest) || matches!(rest, "b" | "d");
        }
        false
    }

    pub fn reg_type(&self) -> String {
        let s = self.sig();
        if s == "s" {
            return "REG_SZ".into();
        }
        if s == "d" {
            return "REG_SZ (double)".into();
        }
        if is_dword_sig(&s) {
            return "REG_DWORD".into();
        }
        if is_qword_sig(&s) {
            return "REG_QWORD".into();
        }
        if self.is_multi() {
            return "REG_MULTI_SZ".into();
        }
        if s == "json" {
            return "REG_SZ (JSON)".into();
        }
        format!("REG_SZ (GVariant {s})")
    }

    pub fn is_numeric_icon(&self) -> bool {
        let rt = self.reg_type();
        rt == "REG_DWORD" || rt == "REG_QWORD"
    }

    pub fn editable(&self) -> bool {
        if matches!(self, Self::Json(_)) {
            return false;
        }
        if self.is_multi() {
            let isig = self.item_sig();
            return !isig.is_empty() && (matches!(isig.as_str(), "s" | "d" | "b") || is_int_sig(&isig));
        }
        true
    }

    pub fn dialog_kind(&self) -> DialogKind {
        let s = self.sig();
        if s == "s" {
            return DialogKind::String;
        }
        if s == "d" {
            return DialogKind::Double;
        }
        if s == "b" {
            return DialogKind::Bool;
        }
        if matches!(s.as_str(), "i" | "u" | "n" | "q" | "y") {
            return DialogKind::Dword;
        }
        if is_qword_sig(&s) {
            return DialogKind::Qword;
        }
        if self.is_multi() {
            return DialogKind::Multi;
        }
        DialogKind::GVariant
    }

    pub fn number(&self) -> i128 {
        match self {
            Self::GVariant(g) => g.as_i128().unwrap_or(0),
            Self::Json(_) => 0,
        }
    }

    pub fn data_text(&self) -> String {
        let s = self.sig();
        match self {
            Self::Json(v) => serde_json::to_string(v).unwrap_or_default(),
            Self::GVariant(g) => {
                if s == "s" {
                    if let GVal::Str(txt) = g {
                        return txt.clone();
                    }
                }
                if is_dword_sig(&s) {
                    let n = self.number();
                    let u = (n as u128 & 0xFFFF_FFFF) as u32;
                    return format!("0x{u:08x} ({n})");
                }
                if is_qword_sig(&s) {
                    let n = self.number();
                    let u = (n as u128 & 0xFFFF_FFFF_FFFF_FFFF) as u64;
                    return format!("0x{u:016x} ({n})");
                }
                if s == "d" {
                    return g.item_text();
                }
                if self.is_multi() {
                    let parts: Vec<String> = self.items().into_iter().map(GVal::item_text).collect();
                    return parts.join(" ");
                }
                g.print_text()
            }
        }
    }

    pub fn tooltip(&self) -> String {
        let s = self.sig();
        if s == "b" {
            return "A boolean (true / false), shown as a DWORD: 1 = true, 0 = false.".into();
        }
        if s == "d" {
            return "A floating point number (double), shown as a string.".into();
        }
        match s.as_str() {
            "i" => return "A signed 32-bit integer.".into(),
            "u" => return "An unsigned 32-bit integer.".into(),
            "n" => return "A signed 16-bit integer.".into(),
            "q" => return "An unsigned 16-bit integer.".into(),
            "y" => return "A byte (0 to 255).".into(),
            "x" => return "A signed 64-bit integer.".into(),
            "t" => return "An unsigned 64-bit integer.".into(),
            _ => {}
        }
        if s == "av" && self.item_sig().is_empty() {
            let mut sigs: Vec<String> = self.items().into_iter().map(GVal::sig).collect();
            sigs.sort();
            sigs.dedup();
            return format!(
                "An array of mixed types ({}): shown as REG_MULTI_SZ, read-only here.",
                sigs.join(", ")
            );
        }
        if self.is_multi() {
            let isig = self.item_sig();
            let name = match isig.as_str() {
                "s" => "strings",
                "i" => "32-bit integers",
                "u" => "unsigned 32-bit integers",
                "b" => "booleans",
                "d" => "doubles",
                "x" => "64-bit integers",
                "t" => "unsigned 64-bit integers",
                "n" => "16-bit integers",
                "q" => "unsigned 16-bit integers",
                "y" => "bytes",
                other => other,
            };
            return format!("An array of {name}, one item per line.");
        }
        if s == "json" {
            return "An app setting that is a JSON object or a mixed list: read-only here.".into();
        }
        if s != "s" {
            return format!("A GVariant of type {s}, edited as GVariant text.");
        }
        String::new()
    }

    /// Canonical `TYPE:TEXT` export/journal text form.
    pub fn to_text(&self) -> String {
        match self {
            Self::Json(v) => format!("json:{}", canonical_json_string(v)),
            Self::GVariant(g) => format!("{}:{}", g.sig(), g.print_text()),
        }
    }

    /// Parse `TYPE:TEXT` export/journal text form.
    pub fn from_text(text: &str) -> Result<Self, BadValue> {
        let Some((sig, rest)) = text.split_once(':') else {
            let head: String = text.chars().take(40).collect();
            return Err(BadValue(format!("no type before ':' in {head:?}")));
        };
        if sig.is_empty() {
            let head: String = text.chars().take(40).collect();
            return Err(BadValue(format!("no type before ':' in {head:?}")));
        }
        if sig == "json" {
            let v: JsonValue =
                serde_json::from_str(rest).map_err(|e| BadValue(format!("bad JSON: {e}")))?;
            return Ok(Self::Json(v));
        }
        if !is_valid_gvariant_sig(sig) {
            return Err(BadValue(format!("unknown type {sig:?}")));
        }
        let g = parse_gvariant(sig, rest)
            .map_err(|e| BadValue(format!("bad {sig} value: {}", e.0)))?;
        Ok(Self::GVariant(g))
    }

    /// Default value for Edit > New > ... Value.
    pub fn default_for(sig: &str) -> Self {
        match sig {
            "s" => Self::GVariant(GVal::Str(String::new())),
            "i" => Self::GVariant(GVal::Int32(0)),
            "x" => Self::GVariant(GVal::Int64(0)),
            "as" => Self::GVariant(GVal::Array {
                elem_sig: "s".into(),
                items: Vec::new(),
            }),
            "av" => Self::GVariant(GVal::Array {
                elem_sig: "v".into(),
                items: Vec::new(),
            }),
            "b" => Self::GVariant(GVal::Bool(false)),
            _ => Self::GVariant(GVal::Str(String::new())),
        }
    }
}

/// Definition of Edit > New > ... items matching classic regedit.
pub struct NewKindSpec {
    pub kind: &'static str,
    pub label: &'static str,
    pub sig: Option<&'static str>,
}

pub const NEW_KINDS: &[NewKindSpec] = &[
    NewKindSpec {
        kind: "string",
        label: "String Value",
        sig: Some("s"),
    },
    NewKindSpec {
        kind: "binary",
        label: "Binary Value",
        sig: None,
    },
    NewKindSpec {
        kind: "dword",
        label: "DWORD (32-bit) Value",
        sig: Some("i"),
    },
    NewKindSpec {
        kind: "qword",
        label: "QWORD (64-bit) Value",
        sig: Some("x"),
    },
    NewKindSpec {
        kind: "multi",
        label: "Multi-String Value",
        sig: Some("as"),
    },
    NewKindSpec {
        kind: "expand",
        label: "Expandable String Value",
        sig: None,
    },
    NewKindSpec {
        kind: "bool",
        label: "Boolean Value (0 / 1)",
        sig: Some("b"),
    },
];

// ------------------------------------------------------------------ formatting helpers

fn canonical_json_string(v: &JsonValue) -> String {
    match v {
        JsonValue::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push_str(": ");
                out.push_str(&canonical_json_string(&map[*k]));
            }
            out.push('}');
            out
        }
        JsonValue::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonical_json_string).collect();
            format!("[{}]", parts.join(", "))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn format_gvariant_double(d: f64) -> String {
    if !d.is_finite() {
        return "0.0".into();
    }
    let s = format!("{d}");
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        format!("{s}.0")
    } else {
        s
    }
}

fn format_plain_double(d: f64) -> String {
    let s = format_gvariant_double(d);
    s.strip_suffix(".0").unwrap_or(&s).to_string()
}

fn format_gvariant_string(s: &str) -> String {
    // GLib uses single quotes unless the string contains single quotes and no double quotes.
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

// ------------------------------------------------------------------ user input parsing

pub fn parse_int(text: &str, sig: &str, base: u32) -> Result<i128, BadValue> {
    let t = text.trim();
    if t.is_empty() {
        return Err(BadValue("Value data is empty.".into()));
    }
    let low = t.to_ascii_lowercase();
    let parsed = if base == 16 {
        let stripped = low.strip_prefix("0x").unwrap_or(&low);
        if let Some(neg) = stripped.strip_prefix('-') {
            i128::from_str_radix(neg, 16).map(|v| -v)
        } else {
            i128::from_str_radix(stripped, 16)
        }
    } else {
        low.parse::<i128>()
    };
    let mut n = parsed.map_err(|_| {
        BadValue(format!(
            "{:?} is not a {} number.",
            t,
            if base == 16 { "hexadecimal" } else { "decimal" }
        ))
    })?;
    let (lo, hi) = int_bounds(sig).ok_or_else(|| BadValue(format!("Not an integer type: {sig}")))?;
    if base == 16 && n > hi && matches!(sig, "i" | "n" | "x") {
        let bits: u32 = match sig {
            "i" => 32,
            "n" => 16,
            "x" => 64,
            _ => 32,
        };
        let modulus = 1_i128 << bits;
        if n < modulus {
            n -= modulus;
        }
    }
    if n < lo || n > hi {
        return Err(BadValue(format!(
            "The number must be between {lo} and {hi} for this type."
        )));
    }
    Ok(n)
}

pub fn parse_double(text: &str) -> Result<f64, BadValue> {
    let t = text.trim();
    let f: f64 = t
        .parse()
        .map_err(|_| BadValue(format!("{t:?} is not a number (use a point for decimals).")))?;
    if !f.is_finite() {
        return Err(BadValue("Not a finite number.".into()));
    }
    Ok(f)
}

pub fn parse_bool(text: &str) -> Result<bool, BadValue> {
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "0x1" | "0x00000001" | "yes" | "on" => Ok(true),
        "0" | "false" | "0x0" | "0x00000000" | "no" | "off" => Ok(false),
        _ => Err(BadValue("A boolean takes 1 (true) or 0 (false).".into())),
    }
}

pub fn parse_item(text: &str, sig: &str) -> Result<GVal, BadValue> {
    match sig {
        "s" => Ok(GVal::Str(text.to_string())),
        "b" => Ok(GVal::Bool(parse_bool(text)?)),
        "d" => Ok(GVal::Double(parse_double(text)?)),
        s if is_int_sig(s) => GVal::from_int_sig(s, parse_int(text, s, 10)?),
        other => Err(BadValue(format!("Items of type {other} cannot be typed here."))),
    }
}

pub fn multi_from_lines(lines: &[&str], like: Option<&Val>) -> Result<Val, BadValue> {
    let non_empty: Vec<&str> = lines.iter().copied().filter(|ln| !ln.is_empty()).collect();
    let isig = like.map(Val::item_sig).filter(|s| !s.is_empty()).unwrap_or_else(|| "s".into());
    let mut parsed = Vec::with_capacity(non_empty.len());
    for ln in non_empty {
        parsed.push(parse_item(ln, &isig)?);
    }
    if let Some(l) = like {
        if l.sig() == "av" {
            let items = parsed.into_iter().map(|g| GVal::Variant(Box::new(g))).collect();
            return Ok(Val::GVariant(GVal::Array {
                elem_sig: "v".into(),
                items,
            }));
        }
    }
    Ok(Val::GVariant(GVal::Array {
        elem_sig: isig,
        items: parsed,
    }))
}

pub fn gvariant_from_text(text: &str, sig: &str) -> Result<Val, BadValue> {
    let g = parse_gvariant(sig, text)
        .map_err(|e| BadValue(format!("Not a GVariant of type {sig}: {}", e.0)))?;
    Ok(Val::GVariant(g))
}

// ------------------------------------------------------------------ GVariant signature validator & splitter

pub fn is_valid_gvariant_sig(sig: &str) -> bool {
    if sig.is_empty() {
        return false;
    }
    match consume_one_sig(sig) {
        Some((_, rest)) => rest.is_empty(),
        None => false,
    }
}

/// Consume one complete GVariant type from the front of `s`, returning `(first_type, rest)`.
pub fn consume_one_sig(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    match bytes[0] {
        b'b' | b'y' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
        | b'v' | b'h' => Some((&s[..1], &s[1..])),
        b'a' | b'm' => {
            let (inner, rest) = consume_one_sig(&s[1..])?;
            let total = 1 + inner.len();
            Some((&s[..total], rest))
        }
        b'(' => {
            let mut pos = 1;
            while pos < s.len() && bytes[pos] != b')' {
                let (part, _) = consume_one_sig(&s[pos..])?;
                pos += part.len();
            }
            if pos >= s.len() || bytes[pos] != b')' {
                return None;
            }
            pos += 1;
            Some((&s[..pos], &s[pos..]))
        }
        b'{' => {
            let (k, rest1) = consume_one_sig(&s[1..])?;
            // Key must be basic type.
            if k.len() != 1 || !matches!(k.as_bytes()[0], b'b' | b'y' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g') {
                return None;
            }
            let (v, rest2) = consume_one_sig(rest1)?;
            if !rest2.starts_with('}') {
                return None;
            }
            let total = 1 + k.len() + v.len() + 1;
            Some((&s[..total], &s[total..]))
        }
        _ => None,
    }
}

fn split_tuple_sigs(tuple_sig: &str) -> Result<Vec<&str>, BadValue> {
    let inner = tuple_sig
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| BadValue(format!("invalid tuple type {tuple_sig}")))?;
    let mut out = Vec::new();
    let mut rest = inner;
    while !rest.is_empty() {
        let (one, next) = consume_one_sig(rest)
            .ok_or_else(|| BadValue(format!("invalid tuple type {tuple_sig}")))?;
        out.push(one);
        rest = next;
    }
    Ok(out)
}

fn split_dict_sig(dict_sig: &str) -> Result<(&str, &str), BadValue> {
    let inner = dict_sig
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| BadValue(format!("invalid dict entry type {dict_sig}")))?;
    let (k, rest) = consume_one_sig(inner)
        .ok_or_else(|| BadValue(format!("invalid dict entry type {dict_sig}")))?;
    let (v, tail) = consume_one_sig(rest)
        .ok_or_else(|| BadValue(format!("invalid dict entry type {dict_sig}")))?;
    if !tail.is_empty() {
        return Err(BadValue(format!("invalid dict entry type {dict_sig}")));
    }
    Ok((k, v))
}

// ------------------------------------------------------------------ GVariant text parser

struct GvParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> GvParser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn eat_char(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let r = self.rest();
        if let Some(after) = r.strip_prefix(word) {
            let boundary = after
                .chars()
                .next()
                .map(|c| !c.is_alphanumeric() && c != '_')
                .unwrap_or(true);
            if boundary {
                self.pos += word.len();
                return true;
            }
        }
        false
    }

    /// Consume an optional type annotation like `@as `, `uint32 `, `int64 `, `byte `, etc.
    fn parse_optional_type_prefix(&mut self) -> Result<Option<String>, BadValue> {
        self.skip_ws();
        if self.eat_char('@') {
            let r = self.rest();
            let Some((sig, _)) = consume_one_sig(r) else {
                return Err(BadValue("invalid @type annotation".into()));
            };
            let s = sig.to_string();
            self.pos += s.len();
            self.skip_ws();
            return Ok(Some(s));
        }
        const KEYWORDS: &[(&str, &str)] = &[
            ("boolean", "b"),
            ("byte", "y"),
            ("int16", "n"),
            ("uint16", "q"),
            ("int32", "i"),
            ("uint32", "u"),
            ("int64", "x"),
            ("uint64", "t"),
            ("double", "d"),
            ("string", "s"),
            ("objectpath", "o"),
            ("signature", "g"),
        ];
        for (kw, sig) in KEYWORDS {
            if self.eat_word(kw) {
                self.skip_ws();
                return Ok(Some((*sig).into()));
            }
        }
        Ok(None)
    }

    fn parse_string_lit(&mut self) -> Result<String, BadValue> {
        self.skip_ws();
        let quote = match self.peek() {
            Some('\'') => '\'',
            Some('"') => '"',
            _ => return Err(BadValue("expected quoted string".into())),
        };
        self.pos += 1;
        let mut out = String::new();
        while let Some(ch) = self.peek() {
            self.pos += ch.len_utf8();
            if ch == quote {
                return Ok(out);
            }
            if ch == '\\' {
                let esc = self
                    .peek()
                    .ok_or_else(|| BadValue("unterminated escape sequence".into()))?;
                self.pos += esc.len_utf8();
                match esc {
                    '\\' => out.push('\\'),
                    '\'' => out.push('\''),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'b' => out.push('\u{08}'),
                    'f' => out.push('\u{0c}'),
                    'a' => out.push('\u{07}'),
                    'v' => out.push('\u{0b}'),
                    'u' => {
                        let hex = self
                            .rest()
                            .get(..4)
                            .ok_or_else(|| BadValue("short \\u escape".into()))?;
                        let cp = u32::from_str_radix(hex, 16)
                            .map_err(|_| BadValue("invalid \\u escape".into()))?;
                        self.pos += 4;
                        let c = char::from_u32(cp)
                            .ok_or_else(|| BadValue("invalid unicode codepoint".into()))?;
                        out.push(c);
                    }
                    'U' => {
                        let hex = self
                            .rest()
                            .get(..8)
                            .ok_or_else(|| BadValue("short \\U escape".into()))?;
                        let cp = u32::from_str_radix(hex, 16)
                            .map_err(|_| BadValue("invalid \\U escape".into()))?;
                        self.pos += 8;
                        let c = char::from_u32(cp)
                            .ok_or_else(|| BadValue("invalid unicode codepoint".into()))?;
                        out.push(c);
                    }
                    other => out.push(other),
                }
            } else {
                out.push(ch);
            }
        }
        Err(BadValue("unterminated string literal".into()))
    }

    fn parse_number_token(&mut self) -> Result<&'a str, BadValue> {
        self.skip_ws();
        let start = self.pos;
        let bytes = self.src.as_bytes();
        if self.pos < bytes.len() && matches!(bytes[self.pos], b'+' | b'-') {
            self.pos += 1;
        }
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_') {
                self.pos += 1;
            } else if matches!(b, b'+' | b'-')
                && self.pos > start
                && matches!(bytes[self.pos - 1], b'e' | b'E')
            {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(BadValue("expected number".into()));
        }
        Ok(&self.src[start..self.pos])
    }

    fn parse_int_val(&mut self, sig: &str) -> Result<GVal, BadValue> {
        let tok = self.parse_number_token()?;
        let (neg, body) = if let Some(rest) = tok.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = tok.strip_prefix('+') {
            (false, rest)
        } else {
            (false, tok)
        };
        let n_abs: i128 = if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X"))
        {
            i128::from_str_radix(hex, 16)
                .map_err(|_| BadValue(format!("invalid integer {tok:?}")))?
        } else if let Some(oct) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
            i128::from_str_radix(oct, 8)
                .map_err(|_| BadValue(format!("invalid integer {tok:?}")))?
        } else if let Some(bin) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
            i128::from_str_radix(bin, 2)
                .map_err(|_| BadValue(format!("invalid integer {tok:?}")))?
        } else {
            body.parse::<i128>()
                .map_err(|_| BadValue(format!("invalid integer {tok:?}")))?
        };
        let n = if neg { -n_abs } else { n_abs };
        let (lo, hi) = int_bounds(sig).ok_or_else(|| BadValue(format!("unknown int type {sig}")))?;
        if n < lo || n > hi {
            return Err(BadValue(format!("integer {n} out of range for {sig}")));
        }
        GVal::from_int_sig(sig, n)
    }

    fn parse_typed(&mut self, expected_sig: &str) -> Result<GVal, BadValue> {
        self.skip_ws();
        if let Some(ann) = self.parse_optional_type_prefix()? {
            if ann != expected_sig {
                return Err(BadValue(format!(
                    "type mismatch: expected {expected_sig}, got {ann}"
                )));
            }
        }
        self.skip_ws();
        match expected_sig {
            "b" => {
                if self.eat_word("true") {
                    Ok(GVal::Bool(true))
                } else if self.eat_word("false") {
                    Ok(GVal::Bool(false))
                } else {
                    Err(BadValue("expected true or false".into()))
                }
            }
            "y" | "n" | "q" | "i" | "u" | "x" | "t" => self.parse_int_val(expected_sig),
            "d" => {
                let tok = self.parse_number_token()?;
                let f = parse_double(tok)?;
                Ok(GVal::Double(f))
            }
            "s" => Ok(GVal::Str(self.parse_string_lit()?)),
            "o" => Ok(GVal::ObjectPath(self.parse_string_lit()?)),
            "g" => Ok(GVal::Signature(self.parse_string_lit()?)),
            "v" => {
                if !self.eat_char('<') {
                    return Err(BadValue("expected '<' for variant".into()));
                }
                let inner = self.parse_inferred()?;
                self.skip_ws();
                if !self.eat_char('>') {
                    return Err(BadValue("expected '>' closing variant".into()));
                }
                Ok(GVal::Variant(Box::new(inner)))
            }
            s if s.starts_with('m') => {
                let elem_sig = &s[1..];
                if self.eat_word("nothing") {
                    return Ok(GVal::Maybe {
                        elem_sig: elem_sig.into(),
                        value: None,
                    });
                }
                let _ = self.eat_word("just");
                let inner = self.parse_typed(elem_sig)?;
                Ok(GVal::Maybe {
                    elem_sig: elem_sig.into(),
                    value: Some(Box::new(inner)),
                })
            }
            s if s.starts_with('a') => {
                let elem_sig = &s[1..];
                if elem_sig.starts_with('{') {
                    let (ksig, vsig) = split_dict_sig(elem_sig)?;
                    if !self.eat_char('{') {
                        return Err(BadValue("expected '{' for dictionary".into()));
                    }
                    let mut items = Vec::new();
                    self.skip_ws();
                    if !self.eat_char('}') {
                        loop {
                            let k = self.parse_typed(ksig)?;
                            self.skip_ws();
                            if !self.eat_char(':') {
                                return Err(BadValue("expected ':' in dictionary".into()));
                            }
                            let v = self.parse_typed(vsig)?;
                            items.push(GVal::DictEntry(Box::new(k), Box::new(v)));
                            self.skip_ws();
                            if self.eat_char(',') {
                                self.skip_ws();
                                if self.eat_char('}') {
                                    break;
                                }
                            } else if self.eat_char('}') {
                                break;
                            } else {
                                return Err(BadValue("expected ',' or '}' in dictionary".into()));
                            }
                        }
                    }
                    Ok(GVal::Array {
                        elem_sig: elem_sig.into(),
                        items,
                    })
                } else {
                    if !self.eat_char('[') {
                        return Err(BadValue("expected '[' for array".into()));
                    }
                    let mut items = Vec::new();
                    self.skip_ws();
                    if !self.eat_char(']') {
                        loop {
                            items.push(self.parse_typed(elem_sig)?);
                            self.skip_ws();
                            if self.eat_char(',') {
                                self.skip_ws();
                                if self.eat_char(']') {
                                    break;
                                }
                            } else if self.eat_char(']') {
                                break;
                            } else {
                                return Err(BadValue("expected ',' or ']' in array".into()));
                            }
                        }
                    }
                    Ok(GVal::Array {
                        elem_sig: elem_sig.into(),
                        items,
                    })
                }
            }
            s if s.starts_with('(') => {
                let elem_sigs = split_tuple_sigs(s)?;
                if !self.eat_char('(') {
                    return Err(BadValue("expected '(' for tuple".into()));
                }
                let mut elems = Vec::with_capacity(elem_sigs.len());
                self.skip_ws();
                if elem_sigs.is_empty() {
                    if !self.eat_char(')') {
                        return Err(BadValue("expected ')' for empty tuple".into()));
                    }
                } else {
                    for (i, es) in elem_sigs.iter().enumerate() {
                        elems.push(self.parse_typed(es)?);
                        self.skip_ws();
                        if i + 1 < elem_sigs.len() {
                            if !self.eat_char(',') {
                                return Err(BadValue("expected ',' in tuple".into()));
                            }
                        } else {
                            let _ = self.eat_char(','); // optional trailing comma (mandatory for 1-tuple)
                            self.skip_ws();
                            if !self.eat_char(')') {
                                return Err(BadValue("expected ')' closing tuple".into()));
                            }
                        }
                    }
                }
                Ok(GVal::Tuple(elems))
            }
            s if s.starts_with('{') => {
                let (ksig, vsig) = split_dict_sig(s)?;
                if !self.eat_char('{') {
                    return Err(BadValue("expected '{' for dict entry".into()));
                }
                let k = self.parse_typed(ksig)?;
                self.skip_ws();
                if !self.eat_char(',') && !self.eat_char(':') {
                    return Err(BadValue("expected ',' or ':' in dict entry".into()));
                }
                let v = self.parse_typed(vsig)?;
                self.skip_ws();
                if !self.eat_char('}') {
                    return Err(BadValue("expected '}' closing dict entry".into()));
                }
                Ok(GVal::DictEntry(Box::new(k), Box::new(v)))
            }
            other => Err(BadValue(format!("unsupported GVariant type {other}"))),
        }
    }

    fn parse_inferred(&mut self) -> Result<GVal, BadValue> {
        self.skip_ws();
        if let Some(ann) = self.parse_optional_type_prefix()? {
            return self.parse_typed(&ann);
        }
        self.skip_ws();
        match self.peek() {
            Some('\'' | '"') => Ok(GVal::Str(self.parse_string_lit()?)),
            Some('<') => self.parse_typed("v"),
            Some('[') => {
                self.pos += 1;
                self.skip_ws();
                if self.eat_char(']') {
                    return Ok(GVal::Array {
                        elem_sig: "s".into(),
                        items: Vec::new(),
                    });
                }
                let first = self.parse_inferred()?;
                let elem_sig = first.sig();
                let mut items = vec![first];
                self.skip_ws();
                while self.eat_char(',') {
                    self.skip_ws();
                    if self.eat_char(']') {
                        return Ok(GVal::Array { elem_sig, items });
                    }
                    items.push(self.parse_typed(&elem_sig)?);
                    self.skip_ws();
                }
                if !self.eat_char(']') {
                    return Err(BadValue("expected ']' in array".into()));
                }
                Ok(GVal::Array { elem_sig, items })
            }
            Some('(') => {
                self.pos += 1;
                self.skip_ws();
                if self.eat_char(')') {
                    return Ok(GVal::Tuple(Vec::new()));
                }
                let mut elems = Vec::new();
                loop {
                    elems.push(self.parse_inferred()?);
                    self.skip_ws();
                    if self.eat_char(',') {
                        self.skip_ws();
                        if self.eat_char(')') {
                            break;
                        }
                    } else if self.eat_char(')') {
                        break;
                    } else {
                        return Err(BadValue("expected ',' or ')' in tuple".into()));
                    }
                }
                Ok(GVal::Tuple(elems))
            }
            Some(_) => {
                if self.eat_word("true") {
                    return Ok(GVal::Bool(true));
                }
                if self.eat_word("false") {
                    return Ok(GVal::Bool(false));
                }
                let tok = self.parse_number_token()?;
                if tok.contains('.') || tok.contains('e') || tok.contains('E') {
                    Ok(GVal::Double(parse_double(tok)?))
                } else {
                    let n: i128 = if let Some(h) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
                        i128::from_str_radix(h, 16)
                            .map_err(|_| BadValue(format!("invalid number {tok:?}")))?
                    } else {
                        tok.parse::<i128>()
                            .map_err(|_| BadValue(format!("invalid number {tok:?}")))?
                    };
                    if n >= i32::MIN as i128 && n <= i32::MAX as i128 {
                        Ok(GVal::Int32(n as i32))
                    } else if n >= i64::MIN as i128 && n <= i64::MAX as i128 {
                        Ok(GVal::Int64(n as i64))
                    } else if n >= 0 && n <= u64::MAX as i128 {
                        Ok(GVal::Uint64(n as u64))
                    } else {
                        Err(BadValue(format!("number {tok:?} out of range")))
                    }
                }
            }
            None => Err(BadValue("unexpected end of input".into())),
        }
    }
}

pub fn parse_gvariant(sig: &str, text: &str) -> Result<GVal, BadValue> {
    let mut p = GvParser::new(text);
    let val = p.parse_typed(sig)?;
    p.skip_ws();
    if !p.rest().is_empty() {
        return Err(BadValue(format!("unexpected trailing text: {:?}", p.rest())));
    }
    Ok(val)
}

// ------------------------------------------------------------------ GVariant binary codec (little-endian)

/// Alignment and fixed size (`Some(n)` if fixed-size, `None` if variable-size) for a GVariant type.
pub fn gvariant_type_info(sig: &str) -> Result<(usize, Option<usize>), BadValue> {
    match sig {
        "b" | "y" => Ok((1, Some(1))),
        "n" | "q" => Ok((2, Some(2))),
        "i" | "u" | "h" => Ok((4, Some(4))),
        "x" | "t" | "d" => Ok((8, Some(8))),
        "s" | "o" | "g" => Ok((1, None)),
        "v" => Ok((8, None)),
        s if s.starts_with('a') || s.starts_with('m') => {
            let (align, _) = gvariant_type_info(&s[1..])?;
            Ok((align, None))
        }
        s if s.starts_with('(') => {
            let elems = split_tuple_sigs(s)?;
            if elems.is_empty() {
                return Ok((1, Some(1)));
            }
            let mut max_align = 1usize;
            let mut offset = 0usize;
            let mut fixed = true;
            for e in elems {
                let (a, fsz) = gvariant_type_info(e)?;
                max_align = max_align.max(a);
                if fixed {
                    if let Some(sz) = fsz {
                        offset = align_up(offset, a) + sz;
                    } else {
                        fixed = false;
                    }
                }
            }
            if fixed {
                Ok((max_align, Some(align_up(offset, max_align))))
            } else {
                Ok((max_align, None))
            }
        }
        s if s.starts_with('{') => {
            let (ks, vs) = split_dict_sig(s)?;
            let (ka, ksz) = gvariant_type_info(ks)?;
            let (va, vsz) = gvariant_type_info(vs)?;
            let max_align = ka.max(va);
            match (ksz, vsz) {
                (Some(k), Some(v)) => {
                    let off = align_up(k, va) + v;
                    Ok((max_align, Some(align_up(off, max_align))))
                }
                _ => Ok((max_align, None)),
            }
        }
        other => Err(BadValue(format!("unknown GVariant type {other}"))),
    }
}

fn align_up(n: usize, align: usize) -> usize {
    if align <= 1 {
        n
    } else {
        (n + align - 1) & !(align - 1)
    }
}

fn framing_offset_size(total_len: usize) -> usize {
    if total_len <= u8::MAX as usize {
        1
    } else if total_len <= u16::MAX as usize {
        2
    } else if total_len <= u32::MAX as usize {
        4
    } else {
        8
    }
}

fn read_offset(data: &[u8], pos: usize, size: usize) -> Result<usize, BadValue> {
    if pos + size > data.len() {
        return Err(BadValue("truncated GVariant framing offset".into()));
    }
    let val = match size {
        1 => data[pos] as usize,
        2 => u16::from_le_bytes([data[pos], data[pos + 1]]) as usize,
        4 => u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize,
        8 => u64::from_le_bytes([
            data[pos],
            data[pos + 1],
            data[pos + 2],
            data[pos + 3],
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]) as usize,
        _ => return Err(BadValue("invalid framing offset size".into())),
    };
    Ok(val)
}

/// Decode little-endian GVariant binary bytes of type `sig`.
pub fn decode_gvariant_bytes(sig: &str, data: &[u8]) -> Result<GVal, BadValue> {
    match sig {
        "b" => Ok(GVal::Bool(data.first().copied().unwrap_or(0) != 0)),
        "y" => Ok(GVal::Byte(data.first().copied().unwrap_or(0))),
        "n" => {
            if data.len() < 2 {
                return Err(BadValue("short int16".into()));
            }
            Ok(GVal::Int16(i16::from_le_bytes([data[0], data[1]])))
        }
        "q" => {
            if data.len() < 2 {
                return Err(BadValue("short uint16".into()));
            }
            Ok(GVal::Uint16(u16::from_le_bytes([data[0], data[1]])))
        }
        "i" => {
            if data.len() < 4 {
                return Err(BadValue("short int32".into()));
            }
            Ok(GVal::Int32(i32::from_le_bytes([
                data[0], data[1], data[2], data[3],
            ])))
        }
        "u" => {
            if data.len() < 4 {
                return Err(BadValue("short uint32".into()));
            }
            Ok(GVal::Uint32(u32::from_le_bytes([
                data[0], data[1], data[2], data[3],
            ])))
        }
        "x" => {
            if data.len() < 8 {
                return Err(BadValue("short int64".into()));
            }
            Ok(GVal::Int64(i64::from_le_bytes(
                data[..8].try_into().unwrap(),
            )))
        }
        "t" => {
            if data.len() < 8 {
                return Err(BadValue("short uint64".into()));
            }
            Ok(GVal::Uint64(u64::from_le_bytes(
                data[..8].try_into().unwrap(),
            )))
        }
        "d" => {
            if data.len() < 8 {
                return Err(BadValue("short double".into()));
            }
            Ok(GVal::Double(f64::from_le_bytes(
                data[..8].try_into().unwrap(),
            )))
        }
        "s" | "o" | "g" => {
            let slice = match data.iter().position(|&b| b == 0) {
                Some(nul) => &data[..nul],
                None => data,
            };
            let txt = String::from_utf8_lossy(slice).into_owned();
            Ok(match sig {
                "o" => GVal::ObjectPath(txt),
                "g" => GVal::Signature(txt),
                _ => GVal::Str(txt),
            })
        }
        "v" => {
            // Variant bytes: <child_data> 0x00 <type_signature>
            let Some(nul) = data.iter().rposition(|&b| b == 0) else {
                return Err(BadValue("variant missing type separator".into()));
            };
            let child_sig = std::str::from_utf8(&data[nul + 1..])
                .map_err(|_| BadValue("variant invalid UTF-8 signature".into()))?;
            if !is_valid_gvariant_sig(child_sig) {
                return Err(BadValue(format!("variant invalid signature {child_sig:?}")));
            }
            let inner = decode_gvariant_bytes(child_sig, &data[..nul])?;
            Ok(GVal::Variant(Box::new(inner)))
        }
        s if s.starts_with('m') => {
            let elem_sig = &s[1..];
            if data.is_empty() {
                return Ok(GVal::Maybe {
                    elem_sig: elem_sig.into(),
                    value: None,
                });
            }
            let (_, fixed_sz) = gvariant_type_info(elem_sig)?;
            let child_slice = if fixed_sz.is_some() {
                data
            } else {
                &data[..data.len() - 1]
            };
            let inner = decode_gvariant_bytes(elem_sig, child_slice)?;
            Ok(GVal::Maybe {
                elem_sig: elem_sig.into(),
                value: Some(Box::new(inner)),
            })
        }
        s if s.starts_with('a') => {
            let elem_sig = &s[1..];
            if data.is_empty() {
                return Ok(GVal::Array {
                    elem_sig: elem_sig.into(),
                    items: Vec::new(),
                });
            }
            let (align, fixed_sz) = gvariant_type_info(elem_sig)?;
            if let Some(sz) = fixed_sz {
                if sz == 0 || data.len() % sz != 0 {
                    return Err(BadValue("misaligned fixed-size GVariant array".into()));
                }
                let mut items = Vec::with_capacity(data.len() / sz);
                for chunk in data.chunks_exact(sz) {
                    items.push(decode_gvariant_bytes(elem_sig, chunk)?);
                }
                return Ok(GVal::Array {
                    elem_sig: elem_sig.into(),
                    items,
                });
            }
            let off_sz = framing_offset_size(data.len());
            let last_end = read_offset(data, data.len() - off_sz, off_sz)?;
            if last_end > data.len() || (data.len() - last_end) % off_sz != 0 {
                return Err(BadValue("corrupt variable-size GVariant array".into()));
            }
            let n_items = (data.len() - last_end) / off_sz;
            let mut items = Vec::with_capacity(n_items);
            let mut start = 0usize;
            for i in 0..n_items {
                let end = read_offset(data, last_end + i * off_sz, off_sz)?;
                let aligned_start = align_up(start, align);
                if aligned_start > end || end > last_end {
                    return Err(BadValue("invalid GVariant array element bounds".into()));
                }
                items.push(decode_gvariant_bytes(elem_sig, &data[aligned_start..end])?);
                start = end;
            }
            Ok(GVal::Array {
                elem_sig: elem_sig.into(),
                items,
            })
        }
        s if s.starts_with('(') || s.starts_with('{') => {
            let is_dict = s.starts_with('{');
            let elem_sigs: Vec<&str> = if is_dict {
                let (k, v) = split_dict_sig(s)?;
                vec![k, v]
            } else {
                split_tuple_sigs(s)?
            };
            if elem_sigs.is_empty() {
                return Ok(GVal::Tuple(Vec::new()));
            }
            let off_sz = framing_offset_size(data.len());
            let mut framing_count = 0usize;
            let mut infos = Vec::with_capacity(elem_sigs.len());
            for (idx, es) in elem_sigs.iter().enumerate() {
                let info = gvariant_type_info(es)?;
                if info.1.is_none() && idx + 1 < elem_sigs.len() {
                    framing_count += 1;
                }
                infos.push(info);
            }
            if framing_count * off_sz > data.len() {
                return Err(BadValue("truncated GVariant tuple framing offsets".into()));
            }
            let payload_end = data.len() - framing_count * off_sz;
            let mut pos = 0usize;
            let mut frame_idx = 0usize;
            let mut elems = Vec::with_capacity(elem_sigs.len());
            for (idx, es) in elem_sigs.iter().enumerate() {
                let (align, fixed_sz) = infos[idx];
                pos = align_up(pos, align);
                let end = if let Some(sz) = fixed_sz {
                    pos + sz
                } else if idx + 1 < elem_sigs.len() {
                    // Framing offsets are stored in reverse order at the end of the container.
                    let off_pos = data.len() - (frame_idx + 1) * off_sz;
                    frame_idx += 1;
                    read_offset(data, off_pos, off_sz)?
                } else {
                    payload_end
                };
                if pos > end || end > payload_end {
                    return Err(BadValue("invalid GVariant tuple element bounds".into()));
                }
                elems.push(decode_gvariant_bytes(es, &data[pos..end])?);
                pos = end;
            }
            if is_dict {
                let mut it = elems.into_iter();
                let k = it.next().unwrap();
                let v = it.next().unwrap();
                Ok(GVal::DictEntry(Box::new(k), Box::new(v)))
            } else {
                Ok(GVal::Tuple(elems))
            }
        }
        other => Err(BadValue(format!("cannot decode GVariant type {other}"))),
    }
}

fn push_offset(buf: &mut Vec<u8>, val: usize, off_sz: usize) {
    match off_sz {
        1 => buf.push(val as u8),
        2 => buf.extend_from_slice(&(val as u16).to_le_bytes()),
        4 => buf.extend_from_slice(&(val as u32).to_le_bytes()),
        8 => buf.extend_from_slice(&(val as u64).to_le_bytes()),
        _ => {}
    }
}

fn choose_framing_size(payload_len: usize, num_offsets: usize) -> usize {
    for sz in [1usize, 2, 4, 8] {
        let total = payload_len + num_offsets * sz;
        let max_val: u128 = if sz == 8 {
            u64::MAX as u128
        } else {
            (1u128 << (sz * 8)) - 1
        };
        if (total as u128) <= max_val {
            return sz;
        }
    }
    8
}

/// Encode a `GVal` into little-endian GVariant binary bytes.
pub fn encode_gvariant_bytes(val: &GVal) -> Result<Vec<u8>, BadValue> {
    let mut out = Vec::new();
    match val {
        GVal::Bool(b) => out.push(if *b { 1 } else { 0 }),
        GVal::Byte(n) => out.push(*n),
        GVal::Int16(n) => out.extend_from_slice(&n.to_le_bytes()),
        GVal::Uint16(n) => out.extend_from_slice(&n.to_le_bytes()),
        GVal::Int32(n) => out.extend_from_slice(&n.to_le_bytes()),
        GVal::Uint32(n) => out.extend_from_slice(&n.to_le_bytes()),
        GVal::Int64(n) => out.extend_from_slice(&n.to_le_bytes()),
        GVal::Uint64(n) => out.extend_from_slice(&n.to_le_bytes()),
        GVal::Double(d) => out.extend_from_slice(&d.to_le_bytes()),
        GVal::Str(s) | GVal::ObjectPath(s) | GVal::Signature(s) => {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        GVal::Variant(inner) => {
            let child = encode_gvariant_bytes(inner)?;
            out.extend_from_slice(&child);
            out.push(0);
            out.extend_from_slice(inner.sig().as_bytes());
        }
        GVal::Maybe { elem_sig, value } => {
            if let Some(inner) = value {
                let child = encode_gvariant_bytes(inner)?;
                out.extend_from_slice(&child);
                let (_, fixed_sz) = gvariant_type_info(elem_sig)?;
                if fixed_sz.is_none() {
                    out.push(0);
                }
            }
        }
        GVal::Array { elem_sig, items } => {
            if items.is_empty() {
                return Ok(out);
            }
            let (align, fixed_sz) = gvariant_type_info(elem_sig)?;
            if fixed_sz.is_some() {
                for it in items {
                    out.extend_from_slice(&encode_gvariant_bytes(it)?);
                }
                return Ok(out);
            }
            let mut ends = Vec::with_capacity(items.len());
            for it in items {
                let pad = align_up(out.len(), align) - out.len();
                out.resize(out.len() + pad, 0);
                out.extend_from_slice(&encode_gvariant_bytes(it)?);
                ends.push(out.len());
            }
            let off_sz = choose_framing_size(out.len(), ends.len());
            for e in ends {
                push_offset(&mut out, e, off_sz);
            }
        }
        GVal::Tuple(elems) => {
            encode_container(elems, &mut out)?;
        }
        GVal::DictEntry(k, v) => {
            encode_container(&[k.as_ref().clone(), v.as_ref().clone()], &mut out)?;
        }
    }
    Ok(out)
}

fn encode_container(elems: &[GVal], out: &mut Vec<u8>) -> Result<(), BadValue> {
    if elems.is_empty() {
        out.push(0);
        return Ok(());
    }
    let mut max_align = 1usize;
    let mut fixed = true;
    let mut var_ends = Vec::new();
    for (idx, e) in elems.iter().enumerate() {
        let esig = e.sig();
        let (align, fixed_sz) = gvariant_type_info(&esig)?;
        max_align = max_align.max(align);
        let pad = align_up(out.len(), align) - out.len();
        out.resize(out.len() + pad, 0);
        out.extend_from_slice(&encode_gvariant_bytes(e)?);
        if fixed_sz.is_none() {
            fixed = false;
            if idx + 1 < elems.len() {
                var_ends.push(out.len());
            }
        }
    }
    if fixed {
        let pad = align_up(out.len(), max_align) - out.len();
        out.resize(out.len() + pad, 0);
    } else if !var_ends.is_empty() {
        let off_sz = choose_framing_size(out.len(), var_ends.len());
        for end in var_ends.into_iter().rev() {
            push_offset(out, end, off_sz);
        }
    }
    Ok(())
}

/// Encode a `dconf-service` `Change(ay)` blob: GVariant `a{smv}`.
pub fn encode_dconf_changeset(changes: &HashMap<String, Option<GVal>>) -> Result<Vec<u8>, BadValue> {
    let mut keys: Vec<&String> = changes.keys().collect();
    keys.sort();
    let mut items = Vec::with_capacity(keys.len());
    for k in keys {
        let mv = match &changes[k] {
            None => GVal::Maybe {
                elem_sig: "v".into(),
                value: None,
            },
            Some(v) => GVal::Maybe {
                elem_sig: "v".into(),
                value: Some(Box::new(GVal::Variant(Box::new(v.clone())))),
            },
        };
        items.push(GVal::DictEntry(
            Box::new(GVal::Str(k.clone())),
            Box::new(mv),
        ));
    }
    let arr = GVal::Array {
        elem_sig: "{smv}".into(),
        items,
    };
    encode_gvariant_bytes(&arr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_reg_types_and_data_text() {
        assert_eq!(Val::of_gval(GVal::Str("hello world".into())).reg_type(), "REG_SZ");
        assert_eq!(Val::of_gval(GVal::Str("hello world".into())).data_text(), "hello world");

        let neg = Val::of_gval(GVal::Int32(-5));
        assert_eq!(neg.reg_type(), "REG_DWORD");
        assert_eq!(neg.data_text(), "0xfffffffb (-5)");

        let big_u = Val::of_gval(GVal::Uint32(4_000_000_000));
        assert_eq!(big_u.reg_type(), "REG_DWORD");
        assert_eq!(big_u.data_text(), "0xee6b2800 (4000000000)");

        let b = Val::of_gval(GVal::Bool(true));
        assert_eq!(b.reg_type(), "REG_DWORD");
        assert_eq!(b.data_text(), "0x00000001 (1)");
        assert_eq!(b.dialog_kind(), DialogKind::Bool);

        let d = Val::of_gval(GVal::Double(1.25));
        assert_eq!(d.reg_type(), "REG_SZ (double)");
        assert_eq!(d.data_text(), "1.25");

        let i64v = Val::of_gval(GVal::Int64(-9_000_000_000));
        assert_eq!(i64v.reg_type(), "REG_QWORD");
        assert_eq!(i64v.data_text(), "0xfffffffde78ee600 (-9000000000)");

        let u64v = Val::of_gval(GVal::Uint64(18_000_000_000_000_000_000));
        assert_eq!(u64v.reg_type(), "REG_QWORD");
        assert_eq!(u64v.data_text(), "0xf9ccd8a1c5080000 (18000000000000000000)");
    }

    #[test]
    fn test_text_roundtrip_all_types() {
        let cases = vec![
            Val::of_gval(GVal::Str("hello 'world'".into())),
            Val::of_gval(GVal::Bool(false)),
            Val::of_gval(GVal::Int32(-5)),
            Val::of_gval(GVal::Uint32(4_000_000_000)),
            Val::of_gval(GVal::Int64(-9_000_000_000)),
            Val::of_gval(GVal::Uint64(18_000_000_000_000_000_000)),
            Val::of_gval(GVal::Double(1.25)),
            Val::of_gval(GVal::Array {
                elem_sig: "s".into(),
                items: vec![GVal::Str("one".into()), GVal::Str("two words".into())],
            }),
            Val::of_gval(GVal::Array {
                elem_sig: "v".into(),
                items: vec![
                    GVal::Variant(Box::new(GVal::Str("x".into()))),
                    GVal::Variant(Box::new(GVal::Int32(3))),
                ],
            }),
            Val::of_gval(GVal::Tuple(vec![GVal::Int32(10), GVal::Int32(20)])),
            Val::of_json(&json!({"k": [1, "x"]})),
        ];
        for c in cases {
            let txt = c.to_text();
            let back = Val::from_text(&txt).expect(&txt);
            assert_eq!(back, c, "roundtrip failed for {txt}");
        }
    }

    #[test]
    fn test_parse_int_hex_twos_complement() {
        assert_eq!(parse_int("ffffffff", "i", 16).unwrap(), -1);
        assert_eq!(parse_int("4294967295", "u", 10).unwrap(), 4_294_967_295);
        assert!(parse_int("4294967296", "u", 10).is_err());
        assert!(parse_int("zz", "i", 16).is_err());
        assert!(parse_int("-1", "u", 10).is_err());
        assert!(parse_int("", "i", 10).is_err());
    }

    #[test]
    fn test_gvariant_binary_roundtrip_and_dconf_changeset() {
        let mut map = HashMap::new();
        map.insert("/org/test/regedit/name".into(), Some(GVal::Str("hello".into())));
        map.insert(
            "/org/test/regedit/size".into(),
            Some(GVal::Tuple(vec![GVal::Int32(800), GVal::Int32(600)])),
        );
        map.insert("/org/test/regedit/deleted".into(), None);
        map.insert(
            "/org/test/regedit/list".into(),
            Some(GVal::Array {
                elem_sig: "s".into(),
                items: vec![GVal::Str("a".into()), GVal::Str("b".into())],
            }),
        );
        let blob = encode_dconf_changeset(&map).unwrap();
        let decoded = decode_gvariant_bytes("a{smv}", &blob).unwrap();
        if let GVal::Array { items, .. } = decoded {
            assert_eq!(items.len(), 4);
        } else {
            panic!("expected array");
        }
    }

    #[test]
    fn test_multi_from_lines_and_json_readonly() {
        let av_ints = Val::of_gval(GVal::Array {
            elem_sig: "v".into(),
            items: vec![
                GVal::Variant(Box::new(GVal::Int32(1))),
                GVal::Variant(Box::new(GVal::Int32(2))),
            ],
        });
        assert!(av_ints.editable());
        let updated = multi_from_lines(&["1", "", "5"], Some(&av_ints)).unwrap();
        assert_eq!(updated.to_text(), "av:[<1>, <5>]");
        assert!(multi_from_lines(&["1", "bad"], Some(&av_ints)).is_err());

        let mixed = Val::of_gval(GVal::Array {
            elem_sig: "v".into(),
            items: vec![
                GVal::Variant(Box::new(GVal::Str("x".into()))),
                GVal::Variant(Box::new(GVal::Int32(3))),
            ],
        });
        assert!(!mixed.editable());
        assert_eq!(mixed.reg_type(), "REG_MULTI_SZ");
        assert_eq!(mixed.data_text(), "x 3");

        let obj = Val::of_json(&json!({"a": 1}));
        assert_eq!(obj.reg_type(), "REG_SZ (JSON)");
        assert!(!obj.editable());
    }
}
