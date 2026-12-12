use crate::error::PackError;

/// Maximum allowed SVG file size (1 MiB).
pub const MAX_SVG_BYTES: usize = 1024 * 1024;

const FORBIDDEN_DECLARATIONS: &[&str] = &["<!entity", "<!doctype", "<!element", "<!attlist"];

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
];

const FORBIDDEN_URL_SCHEMES: &[&str] = &[
    "http://",
    "https://",
    "ftp://",
    "ws://",
    "wss://",
    "file://",
    "javascript:",
    "vbscript:",
    "data:text/html",
    "data:application/javascript",
    "data:text/javascript",
];

/// Validates SVG text fail-closed:
/// - rejects XXE / DOCTYPE (`<!ENTITY`, `<!DOCTYPE`, etc.)
/// - rejects active/embedded elements (`<foreignObject>`, `<script>`, `<audio>`, etc.)
/// - rejects all `on*` event handler attributes
/// - rejects all remote URLs (allowing only exact static `xmlns` SVG/XLink namespace URIs)
/// - requires `shape-rendering="crispEdges"` on the root `<svg>` element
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

    let lower = svg.to_ascii_lowercase();
    for decl in FORBIDDEN_DECLARATIONS {
        if lower.contains(decl) {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: format!("forbidden XML declaration '{decl}'"),
            });
        }
    }

    // Scan tags carefully to validate element names, attributes, root <svg>, and URLs.
    let bytes = svg.as_bytes();
    let mut i = 0usize;
    let mut saw_root_svg = false;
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
        // Skip processing instructions `<?xml ... ?>`
        if svg[i..].starts_with("<?") {
            let Some(end) = svg[i + 2..].find("?>") else {
                return Err(PackError::SvgSecurityViolation {
                    path: path.to_owned(),
                    reason: "unterminated XML processing instruction".to_owned(),
                });
            };
            i = i + 2 + end + 2;
            continue;
        }
        // Reject CDATA sections that could hide scripts/entities in loose parsers
        if svg[i..].starts_with("<![") {
            return Err(PackError::SvgSecurityViolation {
                path: path.to_owned(),
                reason: "CDATA/marked sections are forbidden in pack SVGs".to_owned(),
            });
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
        // Strip optional namespace prefix (e.g. `svg:script` -> `script`)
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
            let attrs_str = after_slash[name_end..].trim_end_matches('/').trim();
            let is_root = !saw_root_svg && local_name == "svg";
            if is_root {
                saw_root_svg = true;
            }
            let has_crisp = scan_tag_attributes(path, attrs_str, is_root)?;
            if is_root {
                root_has_crisp_edges = has_crisp;
            }
        }

        i = tag_end + 1;
    }

    if !saw_root_svg {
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

    // Final defense-in-depth scan of full SVG text after stripping exact static SVG xmlns URIs.
    let scrubbed = lower
        .replace("http://www.w3.org/2000/svg", "")
        .replace("http://www.w3.org/1999/xlink", "");
    for scheme in FORBIDDEN_URL_SCHEMES {
        if scrubbed.contains(scheme) {
            return Err(PackError::RemoteUrlForbidden {
                location: path.to_owned(),
                value: (*scheme).to_owned(),
            });
        }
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
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &attrs[name_start..i];
        let attr_lower = attr_name.to_ascii_lowercase();

        // Reject any `on*` event handler attribute (e.g. onload, onclick, onerror, onbegin).
        if attr_lower.len() >= 3
            && attr_lower.starts_with("on")
            && attr_lower.as_bytes()[2].is_ascii_alphabetic()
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
            continue;
        }
        i += 1; // consume '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let value = if bytes[i] == b'"' || bytes[i] == b'\'' {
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
            let val = &attrs[val_start..i];
            i += 1;
            val
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attrs[val_start..i]
        };

        let val_trimmed = value.trim();
        let val_lower = val_trimmed.to_ascii_lowercase();

        let is_allowed_xmlns = (attr_lower == "xmlns" && val_lower == "http://www.w3.org/2000/svg")
            || (attr_lower == "xmlns:xlink" && val_lower == "http://www.w3.org/1999/xlink");

        if !is_allowed_xmlns {
            for scheme in FORBIDDEN_URL_SCHEMES {
                if val_lower.contains(scheme) {
                    return Err(PackError::RemoteUrlForbidden {
                        location: format!("{path}@{attr_name}"),
                        value: val_trimmed.to_owned(),
                    });
                }
            }
            // Reject protocol-relative remote references like `//evil.example/x.png`.
            if matches!(attr_lower.as_str(), "href" | "xlink:href" | "src")
                && val_trimmed.starts_with("//")
            {
                return Err(PackError::RemoteUrlForbidden {
                    location: format!("{path}@{attr_name}"),
                    value: val_trimmed.to_owned(),
                });
            }
        }

        if is_root_svg && attr_lower == "shape-rendering" && val_trimmed == "crispEdges" {
            found_crisp = true;
        }
    }

    Ok(found_crisp)
}
