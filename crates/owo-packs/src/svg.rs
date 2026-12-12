use crate::error::PackError;
use crate::validate::FORBIDDEN_URL_SCHEMES;

/// Maximum allowed SVG file size (1 MiB).
pub const MAX_SVG_BYTES: usize = 1024 * 1024;

const FORBIDDEN_ELEMENTS: &[&str] = &[
    "foreignobject",
    "script",
    "audio",
    "video",
    "iframe",
    "object",
    "embed",
    "handler",
    "listener",
    "style",
    "animate",
    "animatetransform",
    "animatemotion",
    "animatecolor",
    "set",
    "feimage",
    "link",
    "a",
];

/// Validates SVG text fail-closed:
/// - rejects all `<!...>` declarations (XXE `<!ENTITY`, `<!DOCTYPE`, CDATA) except comments
/// - rejects all `<?...?>` processing instructions except strict `<?xml ...?>`
/// - rejects active/embedded/style/SMIL elements (`<foreignObject>`, `<script>`, `<audio>`,
///   `<style>`, `<set>`, `<animate*>`, `<feImage>`, `<a>`, etc.)
/// - rejects all `on*` event handler attributes (including namespaced `svg:on*`)
/// - rejects stray `/` or unquoted/malformed attribute syntax inside tags (zero DoS loops)
/// - rejects numeric character references (`&#`) and remote/data URLs (allowing only exact
///   static `xmlns` SVG/XLink namespace URIs and local `url(#id)` references)
/// - requires root element to be `<svg>` with `shape-rendering="crispEdges"`
pub fn validate_svg_named(path: &str, svg: &str) -> Result<(), PackError> {
    if svg.len() > MAX_SVG_BYTES {
        return Err(PackError::SvgSecurityViolation {
            path: path.to_owned(),
            reason: format!("SVG exceeds {MAX_SVG_BYTES} byte cap"),
        });
    }
    if svg.as_bytes().contains(&0) {
        return Err(PackError::SvgSecurityViolation {
            path: path.to_owned(),
            reason: "SVG contains NUL byte".to_owned(),
        });
    }

    let bytes = svg.as_bytes();
    let mut i = 0usize;
    let mut saw_first_element = false;
    let mut root_has_crisp_edges = false;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        // Skip XML comments `<!-- ... -->`
        if svg[i..].starts_with("<!--") {
            let Some(end) = svg[i + 4..].find("-->") else {
                return Err(PackError::SvgSecurityViolation {
                    path: path.to_owned(),
                    reason: "unterminated XML comment".to_owned(),
                });
            };
            i = i + 4 + end + 3;
            continue;
        }
        // Reject ALL `<!...>` declarations (DOCTYPE, ENTITY, ELEMENT, ATTLIST, CDATA)
        if svg[i..].starts_with("<!") {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: "XML declarations (DOCTYPE/ENTITY/CDATA) are forbidden in pack SVGs"
                    .to_owned(),
            });
        }
        // Allow ONLY strict `<?xml ...?>` declaration; reject `<?xml-stylesheet ...?>` and others.
        if svg[i..].starts_with("<?") {
            let Some(end) = svg[i + 2..].find("?>") else {
                return Err(PackError::SvgSecurityViolation {
                    path: path.to_owned(),
                    reason: "unterminated XML processing instruction".to_owned(),
                });
            };
            let pi_body = &svg[i + 2..i + 2 + end];
            let pi_lower = pi_body.trim_start().to_ascii_lowercase();
            let is_xml_decl = pi_lower == "xml"
                || pi_lower
                    .strip_prefix("xml")
                    .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace()));
            if !is_xml_decl || contains_forbidden_url_normalized(&pi_lower) {
                return Err(PackError::SvgSecurityViolation {
                    path: path.to_owned(),
                    reason: "forbidden XML processing instruction".to_owned(),
                });
            }
            i = i + 2 + end + 2;
            continue;
        }

        let tag_end = find_tag_end(svg, i).ok_or_else(|| PackError::SvgSecurityViolation {
            path: path.to_owned(),
            reason: "unterminated XML tag".to_owned(),
        })?;
        let tag_body = &svg[i + 1..tag_end];
        let trimmed = tag_body.trim();
        if trimmed.is_empty() {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: "empty XML tag".to_owned(),
            });
        }

        let is_closing = trimmed.starts_with('/');
        let after_slash = if is_closing {
            trimmed[1..].trim_start()
        } else {
            trimmed
        };
        let name_end = after_slash
            .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
            .unwrap_or(after_slash.len());
        let raw_name = &after_slash[..name_end];
        if raw_name.is_empty() {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: "missing XML element name".to_owned(),
            });
        }
        let local_name = raw_name
            .rsplit_once(':')
            .map_or(raw_name, |(_, local)| local)
            .to_ascii_lowercase();

        if FORBIDDEN_ELEMENTS.contains(&local_name.as_str()) {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: format!("forbidden SVG element '<{local_name}>'"),
            });
        }

        if !is_closing {
            // Only a literal `/>` (no space between `/` and `>`) is valid XML self-closing syntax.
            let raw_rest = &after_slash[name_end..];
            if raw_rest.starts_with('/') && raw_rest != "/" {
                return Err(PackError::SvgSecurityViolation {
                    path: path.to_owned(),
                    reason: "malformed '/' delimiter inside SVG opening tag".to_owned(),
                });
            }
            let without_self_close = if tag_body.ends_with('/') {
                raw_rest.strip_suffix('/').unwrap_or(raw_rest)
            } else {
                raw_rest
            };
            let attrs_str = without_self_close.trim();

            let is_root = !saw_first_element;
            saw_first_element = true;
            if is_root && local_name != "svg" {
                return Err(PackError::SvgSecurityViolation {
                    path: path.to_owned(),
                    reason: format!("root element must be <svg>, found '<{local_name}>'"),
                });
            }
            let has_crisp = scan_tag_attributes(path, attrs_str, is_root)?;
            if is_root {
                root_has_crisp_edges = has_crisp;
            }
        }

        i = tag_end + 1;
    }

    if !saw_first_element {
        return Err(PackError::SvgSecurityViolation {
            path: path.to_owned(),
            reason: "missing root <svg> element".to_owned(),
        });
    }
    if !root_has_crisp_edges {
        return Err(PackError::SvgMissingCrispEdges {
            path: path.to_owned(),
        });
    }

    // Defense-in-depth scan of full SVG text after stripping exact static SVG xmlns URIs.
    let scrubbed = svg
        .to_ascii_lowercase()
        .replace("http://www.w3.org/2000/svg", "")
        .replace("http://www.w3.org/1999/xlink", "");
    if let Some(scheme) = find_forbidden_scheme(&scrubbed) {
        return Err(PackError::RemoteUrlForbidden {
            location: path.to_owned(),
            value: scheme.to_owned(),
        });
    }

    Ok(())
}

fn find_tag_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut idx = start + 1;
    while idx < bytes.len() {
        let b = bytes[idx];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }
        idx += 1;
    }
    None
}

fn scan_tag_attributes(path: &str, attrs: &str, is_root_svg: bool) -> Result<bool, PackError> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    let mut found_crisp = false;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'/' || bytes[i] == b'=' {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: "malformed delimiter inside SVG tag attributes".to_owned(),
            });
        }

        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &attrs[name_start..i];
        if attr_name.is_empty() {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: "empty SVG attribute name".to_owned(),
            });
        }
        let attr_lower = attr_name.to_ascii_lowercase();
        let attr_local = attr_lower
            .rsplit_once(':')
            .map_or(attr_lower.as_str(), |(_, local)| local);

        // Reject any `on*` event handler attribute (including namespaced `svg:onload`).
        if attr_local.len() >= 3
            && attr_local.starts_with("on")
            && attr_local.as_bytes()[2].is_ascii_alphabetic()
        {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: format!("forbidden SVG event attribute '{attr_name}'"),
            });
        }

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: format!("malformed SVG attribute '{attr_name}' missing '='"),
            });
        }
        i += 1; // consume '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: format!("SVG attribute '{attr_name}' value must be quoted"),
            });
        }

        let quote = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: "unterminated SVG attribute quote".to_owned(),
            });
        }
        let val_trimmed = attrs[val_start..i].trim();
        i += 1;

        // Reject numeric/hex XML character references (`&#...;`) that can obfuscate schemes/URIs.
        if val_trimmed.contains("&#") {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: format!("numeric XML character references forbidden in '{attr_name}'"),
            });
        }

        let val_lower = val_trimmed.to_ascii_lowercase();
        let is_allowed_xmlns = (attr_lower == "xmlns" && val_lower == "http://www.w3.org/2000/svg")
            || (attr_lower == "xmlns:xlink" && val_lower == "http://www.w3.org/1999/xlink");

        if !is_allowed_xmlns {
            // Strip ASCII whitespace & control chars so `ht\ttps://` or `java\tscript:` cannot bypass.
            let compact: String = val_lower
                .chars()
                .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
                .collect();
            if find_forbidden_scheme(&compact).is_some() {
                return Err(PackError::RemoteUrlForbidden {
                    location: format!("{path}@{attr_name}"),
                    value: val_trimmed.to_owned(),
                });
            }
            if matches!(attr_local, "href" | "src") && compact.starts_with("//") {
                return Err(PackError::RemoteUrlForbidden {
                    location: format!("{path}@{attr_name}"),
                    value: val_trimmed.to_owned(),
                });
            }
            // Any CSS `url(...)` inside an attribute must strictly target a local fragment `#id`.
            validate_css_urls_local_only(path, attr_name, &compact)?;
        }

        if is_root_svg && attr_lower == "shape-rendering" && val_trimmed == "crispEdges" {
            found_crisp = true;
        }
    }

    Ok(found_crisp)
}

fn validate_css_urls_local_only(path: &str, attr_name: &str, compact: &str) -> Result<(), PackError> {
    let mut rest = compact;
    while let Some(pos) = rest.find("url(") {
        let after = &rest[pos + 4..];
        let Some(end) = after.find(')') else {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: format!("unterminated url(...) in '{attr_name}'"),
            });
        };
        let target = after[..end].trim_matches(|c| c == '"' || c == '\'');
        if !target.starts_with('#') || target.len() < 2 {
            return Err(PackError::RemoteUrlForbidden {
                location: format!("{path}@{attr_name}"),
                value: format!("url({target})"),
            });
        }
        rest = &after[end + 1..];
    }
    Ok(())
}

fn contains_forbidden_url_normalized(lower: &str) -> bool {
    let compact: String = lower
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .collect();
    find_forbidden_scheme(&compact).is_some() || compact.contains("//")
}

fn find_forbidden_scheme(s: &str) -> Option<&'static str> {
    FORBIDDEN_URL_SCHEMES
        .iter()
        .copied()
        .find(|scheme| s.contains(scheme))
}
