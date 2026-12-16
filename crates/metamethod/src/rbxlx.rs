//! Validador e sanitizador de arquivos `.rbxlx` exportados por `saveinstance`.
//!
//! Corrige problemas comuns que impedem o Roblox Studio / `rbx_xml` de abrir o
//! arquivo: cabeçalho `<roblox>` incompleto, propriedades `Unscaled*` com `NaN`,
//! `NaN`/`Inf` em campos numéricos, overflows de `int`/`int64`/`token` e `<Ref>`
//! apontando para referents inexistentes.

use std::collections::HashSet;
use std::path::Path;

const ROBLOX_HEADER: &str = concat!(
    r#"<roblox xmlns:xmime="http://www.w3.org/2005/05/xmlmime" "#,
    r#"xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" "#,
    r#"xsi:noNamespaceSchemaLocation="http://www.roblox.com/roblox.xsd" version="4">"#,
);

const UNSCALED_NAMES: &[&str] = &[
    "UnscaledCofm",
    "UnscaledVolInertiaDiags",
    "UnscaledVolInertiaOffDiags",
    "UnscaledVolume",
];

const FLOAT_TAGS: &[&str] = &[
    "float", "double", "X", "Y", "Z", "R00", "R01", "R02", "R10", "R11", "R12", "R20", "R21",
    "R22", "XS", "XO", "YS", "YO", "S", "O", "R", "G", "B", "Min", "Max",
];

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RbxlxFixReport {
    pub fixed_header: bool,
    pub removed_unscaled: usize,
    pub fixed_nan: usize,
    pub fixed_inf: usize,
    pub clamped_ints: usize,
    pub fixed_refs: usize,
}

fn collect_referents(xml: &str) -> HashSet<String> {
    let mut refs = HashSet::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("referent=\"") {
        let after = &rest[pos + "referent=\"".len()..];
        if let Some(end) = after.find('"') {
            refs.insert(after[..end].to_string());
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    refs
}

fn attr_value<'a>(tag_attrs: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("{key}=\"");
    let pos = tag_attrs.find(&pat)?;
    let after = &tag_attrs[pos + pat.len()..];
    let end = after.find('"')?;
    Some(&after[..end])
}

fn sanitize_float_text(txt: &str, report: &mut RbxlxFixReport) -> Option<String> {
    let trimmed = txt.trim();
    let low = trimmed.to_ascii_lowercase();
    if low == "nan" || low == "-nan" {
        report.fixed_nan += 1;
        Some("0".to_string())
    } else if low == "inf" || low == "+inf" {
        report.fixed_inf += 1;
        Some("9999999".to_string())
    } else if low == "-inf" {
        report.fixed_inf += 1;
        Some("-9999999".to_string())
    } else {
        None
    }
}

fn clamp_signed(txt: &str, min: i128, max: i128, report: &mut RbxlxFixReport) -> Option<String> {
    let trimmed = txt.trim();
    if let Ok(v) = trimmed.parse::<i128>() {
        if v < min {
            report.clamped_ints += 1;
            return Some(min.to_string());
        }
        if v > max {
            report.clamped_ints += 1;
            return Some(max.to_string());
        }
        return None;
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if f.is_nan() {
            report.fixed_nan += 1;
            return Some("0".to_string());
        }
        if f <= min as f64 {
            report.clamped_ints += 1;
            return Some(min.to_string());
        }
        if f >= max as f64 {
            report.clamped_ints += 1;
            return Some(max.to_string());
        }
    }
    None
}

fn clamp_u32(txt: &str, report: &mut RbxlxFixReport) -> Option<String> {
    clamp_signed(txt, 0, u32::MAX as i128, report)
}

/// Sanitiza o conteúdo XML de um `.rbxlx` em memória e devolve `(novo_xml, relatorio)`.
pub fn sanitize_rbxlx(input: &str) -> (String, RbxlxFixReport) {
    let mut report = RbxlxFixReport::default();
    let refs = collect_referents(input);
    let mut out = String::with_capacity(input.len());

    let mut idx = 0usize;
    let bytes = input.as_bytes();
    let mut in_properties = false;
    let mut skip_protected = false;
    let mut saw_external = input.contains("<External>");

    while idx < bytes.len() {
        let Some(rel_lt) = input[idx..].find('<') else {
            out.push_str(&input[idx..]);
            break;
        };
        out.push_str(&input[idx..idx + rel_lt]);
        let tag_start = idx + rel_lt;
        let Some(rel_gt) = input[tag_start..].find('>') else {
            out.push_str(&input[tag_start..]);
            break;
        };
        let tag_end = tag_start + rel_gt + 1;
        let tag_raw = &input[tag_start..tag_end];

        if skip_protected {
            out.push_str(tag_raw);
            if tag_raw.starts_with("</ProtectedString>") {
                skip_protected = false;
            }
            idx = tag_end;
            continue;
        }

        if tag_raw.starts_with("<roblox") && !tag_raw.contains("xmlns:xmime") {
            out.push_str(ROBLOX_HEADER);
            report.fixed_header = true;
            if !saw_external {
                out.push_str("\n\t<External>null</External>\n\t<External>nil</External>\n");
                saw_external = true;
            }
            idx = tag_end;
            continue;
        }

        if tag_raw == "<Properties>" {
            in_properties = true;
            out.push_str(tag_raw);
            idx = tag_end;
            continue;
        }
        if tag_raw == "</Properties>" {
            in_properties = false;
            out.push_str(tag_raw);
            idx = tag_end;
            continue;
        }
        if tag_raw.starts_with("<ProtectedString") && !tag_raw.ends_with("/>") {
            skip_protected = true;
            out.push_str(tag_raw);
            idx = tag_end;
            continue;
        }

        if in_properties && !tag_raw.starts_with("</") && !tag_raw.ends_with("/>") {
            let inner = &tag_raw[1..tag_raw.len() - 1];
            let (tag_name, attrs) = match inner.find(char::is_whitespace) {
                Some(sp) => (&inner[..sp], &inner[sp..]),
                None => (inner, ""),
            };

            if let Some(prop_name) = attr_value(attrs, "name") {
                if UNSCALED_NAMES.contains(&prop_name) {
                    let close_tag = format!("</{tag_name}>");
                    if let Some(rel_close) = input[tag_end..].find(&close_tag) {
                        let body = &input[tag_end..tag_end + rel_close];
                        if body.to_ascii_lowercase().contains("nan") {
                            report.removed_unscaled += 1;
                            idx = tag_end + rel_close + close_tag.len();
                            continue;
                        }
                    }
                }
            }

            if tag_name == "Ref" {
                let close_tag = "</Ref>";
                if let Some(rel_close) = input[tag_end..].find(close_tag) {
                    let body = input[tag_end..tag_end + rel_close].trim();
                    out.push_str(tag_raw);
                    if !body.is_empty() && body != "null" && !refs.contains(body) {
                        out.push_str("null");
                        report.fixed_refs += 1;
                    } else {
                        out.push_str(&input[tag_end..tag_end + rel_close]);
                    }
                    out.push_str(close_tag);
                    idx = tag_end + rel_close + close_tag.len();
                    continue;
                }
            }

            if FLOAT_TAGS.contains(&tag_name) {
                let close_tag = format!("</{tag_name}>");
                if let Some(rel_close) = input[tag_end..].find(&close_tag) {
                    let body = &input[tag_end..tag_end + rel_close];
                    if !body.contains('<') {
                        out.push_str(tag_raw);
                        if let Some(repl) = sanitize_float_text(body, &mut report) {
                            out.push_str(&repl);
                        } else {
                            out.push_str(body);
                        }
                        out.push_str(&close_tag);
                        idx = tag_end + rel_close + close_tag.len();
                        continue;
                    }
                }
            }

            if matches!(tag_name, "int" | "int64" | "token" | "Color3uint8" | "BrickColor") {
                let close_tag = format!("</{tag_name}>");
                if let Some(rel_close) = input[tag_end..].find(&close_tag) {
                    let body = &input[tag_end..tag_end + rel_close];
                    if !body.contains('<') {
                        let repl = match tag_name {
                            "int" => clamp_signed(body, i32::MIN as i128, i32::MAX as i128, &mut report),
                            "int64" => clamp_signed(body, i64::MIN as i128, i64::MAX as i128, &mut report),
                            _ => clamp_u32(body, &mut report),
                        };
                        out.push_str(tag_raw);
                        out.push_str(repl.as_deref().unwrap_or(body));
                        out.push_str(&close_tag);
                        idx = tag_end + rel_close + close_tag.len();
                        continue;
                    }
                }
            }
        }

        out.push_str(tag_raw);
        idx = tag_end;
    }

    (out, report)
}

/// Lê `src`, sanitiza e grava em `dst` atomicamente via arquivo temporário.
pub fn fix_rbxlx_file(src: &Path, dst: &Path) -> Result<RbxlxFixReport, String> {
    let raw = std::fs::read_to_string(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let (fixed, report) = sanitize_rbxlx(&raw);
    let tmp = dst.with_extension("rbxlx.tmp");
    std::fs::write(&tmp, fixed.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dst).map_err(|e| format!("rename {}: {e}", dst.display()))?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitiza_header_nan_inf_int64_e_refs() {
        let sample = r#"<roblox version="4"><Item class="Workspace" referent="0"><Properties><Vector3 name="UnscaledCofm"><X>nan</X><Y>nan</Y><Z>nan</Z></Vector3><float name="UnscaledVolume">NAN</float><float name="MaxTorque">inf</float><UDim2 name="Size"><XS>0</XS><XO>0</XO><YS>nan</YS><YO>0</YO></UDim2><int64 name="Value">9223372036854776000</int64><Ref name="CameraSubject">999</Ref><Ref name="Self">0</Ref><ProtectedString name="Source">local x = nan / inf</ProtectedString></Properties></Item></roblox>"#;
        let (out, rep) = sanitize_rbxlx(sample);
        assert!(rep.fixed_header);
        assert_eq!(rep.removed_unscaled, 2);
        assert_eq!(rep.fixed_nan, 1);
        assert_eq!(rep.fixed_inf, 1);
        assert_eq!(rep.clamped_ints, 1);
        assert_eq!(rep.fixed_refs, 1);
        assert!(out.contains("xmlns:xmime="));
        assert!(out.contains("<External>null</External>"));
        assert!(!out.contains("UnscaledCofm"));
        assert!(!out.contains("UnscaledVolume"));
        assert!(out.contains("<float name=\"MaxTorque\">9999999</float>"));
        assert!(out.contains("<YS>0</YS>"));
        assert!(out.contains("<int64 name=\"Value\">9223372036854775807</int64>"));
        assert!(out.contains("<Ref name=\"CameraSubject\">null</Ref>"));
        assert!(out.contains("<Ref name=\"Self\">0</Ref>"));
        assert!(out.contains("local x = nan / inf"));
    }
}
