#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! OwO Calc (`owo-calcd`) Zone B1 offline exact-decimal notebook calculator daemon.

pub mod core;
pub mod doctor;
pub mod fx_config;
pub mod sanitize;
pub mod service;
pub mod service_mathmd;
pub mod store;

/// Embedded workspace component manifest (`apps/owo-calc/owo-component.json`).
pub const COMPONENT_MANIFEST_JSON: &str = include_str!("../owo-component.json");

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use owo_ctl::{
        Envelope, ErrorCode, ForwardedServiceCall, JournalPolicy, MAX_FRAME_BYTES, PeerRole,
        SummaryState, encode_frame,
    };
    use serde_json::{Map, Value, json};

    use crate::core::limits::{
        MAX_EVAL_STEPS_PER_TAB, MAX_EXPR_DEPTH, MAX_STATE_PAYLOAD_BYTES, MAX_TAB_BYTES,
        MAX_TAB_LINES, MAX_TAB_REVISIONS, MAX_TAB_REVISIONS_BYTES,
    };
    use crate::core::mathmd::evaluate_tab;
    use crate::core::number::{Dec128, NumberError};
    use crate::core::types::{CoreError, TabLineBitset};
    use crate::sanitize::{
        CONTENT_TRUST_UNTRUSTED_DATA, contains_forbidden_control_or_bidi, sanitize_multiline,
        sanitize_single_line,
    };
    use crate::service::{CALC_SERVICE_ID, CALC_TOOL_NAMES, CalcService, calc_ability_manifest};
    use crate::store::{
        HardenedWorkbookStore, ManagedSlug, SimWorkbookStore, StoreError, TabId,
        ValidatedRepoPath, WorkbookId, WorkbookStore, managed_mirror_path,
    };

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempCalcDir(PathBuf);

    impl TempCalcDir {
        fn new(label: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "owo-calc-unit-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root)?;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
            Ok(Self(root))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempCalcDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_call(
        action: &str,
        args: Value,
        idempotency_key: Option<&str>,
    ) -> ForwardedServiceCall {
        let arguments = match args {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        ForwardedServiceCall {
            service_id: CALC_SERVICE_ID.to_owned(),
            action: action.to_owned(),
            arguments,
            timeout_ms: None,
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: idempotency_key.map(str::to_owned),
            target_host: None,
            approval_token: None,
            caller_pid: Some(1234),
            caller_service_id: None,
            caller_role: Some(PeerRole::Client),
        }
    }

    /// Recursively asserts every decoded `Value::String` leaf has zero forbidden control/bidi/tag
    /// chars and zero leftover ANSI parameter residue (`[31m`).
    fn assert_json_strings_sanitized(value: &Value, key: Option<&str>) {
        match value {
            Value::String(s) => {
                let allow_nl = key == Some("source_text");
                assert!(
                    !contains_forbidden_control_or_bidi(s, allow_nl),
                    "decoded JSON string leaf (key={key:?}) contains forbidden char: {s:?}"
                );
                assert!(
                    !s.contains("[31m"),
                    "decoded JSON string leaf (key={key:?}) contains ANSI residue: {s:?}"
                );
            }
            Value::Array(items) => {
                for item in items {
                    assert_json_strings_sanitized(item, key);
                }
            }
            Value::Object(map) => {
                for (k, v) in map {
                    assert!(
                        !contains_forbidden_control_or_bidi(k, false),
                        "decoded JSON object key contains forbidden char: {k:?}"
                    );
                    assert_json_strings_sanitized(v, Some(k.as_str()));
                }
            }
            _ => {}
        }
    }

    #[test]
    fn exact_decimal_no_float_drift_and_checked_bounds() -> Result<(), Box<dyn std::error::Error>> {
        let a = Dec128::parse("0.1")?;
        let b = Dec128::parse("0.2")?;
        assert_eq!(a.checked_add(b)?.to_string(), "0.3");
        assert_eq!(
            Dec128::parse("10")?.checked_div(Dec128::parse("4")?)?.to_string(),
            "2.5"
        );
        assert_eq!(
            Dec128::parse("1")?.checked_div(Dec128::parse("3")?)?.to_string(),
            "0.3333333333333333333333333333"
        );
        assert_eq!(
            Dec128::parse("2")?.checked_div(Dec128::parse("3")?)?.to_string(),
            "0.6666666666666666666666666667"
        );
        assert_eq!(
            Dec128::parse("1")?.checked_div(Dec128::zero()),
            Err(NumberError::DivisionByZero)
        );
        let max_dec = Dec128::from_parts(i128::MAX, 0)?;
        assert_eq!(
            max_dec.checked_add(Dec128::parse("1")?),
            Err(NumberError::Overflow)
        );
        assert_eq!(Dec128::parse("-0.00")?, Dec128::zero());
        assert!(Dec128::parse("-1.5")? < Dec128::parse("0.25")?);
        assert!(Dec128::parse("1.2")? < Dec128::parse("1.21")?);

        // Long trailing fractional zeros parse cleanly without premature u128 overflow.
        let long_zeros = format!("1.{}", "0".repeat(50));
        assert_eq!(Dec128::parse(&long_zeros)?.to_string(), "1");

        // Widening multiplication: π * π and (1 / 3) * (1 / 3) succeed with exact 28-digit rounding.
        let pi_sq = evaluate_tab("π * π")?;
        assert_eq!(pi_sq.error_count, 0);
        assert_eq!(
            pi_sq.kpi.as_deref(),
            Some("9.869604401089358618834491")
        );
        let third_sq = evaluate_tab("1 / 3\nprev * prev")?;
        assert_eq!(third_sq.error_count, 0);
        assert_eq!(
            third_sq.kpi.as_deref(),
            Some("0.1111111111111111111111111111")
        );

        // checked_div carry at q == i128::MAX with scale > 0 scales down cleanly (no spurious Overflow).
        let edge_num = Dec128::from_parts(136_112_946_768_375_385_385_349_842_972_707_284_582, 27)?;
        let edge_quot = edge_num.checked_div(Dec128::parse("8")?)?;
        assert_eq!(edge_quot.to_string(), "17014118346.046923173168730371588410573");
        Ok(())
    }

    #[test]
    fn mathmd_frontmatter_vars_prev_utf8_ops_and_limits() -> Result<(), Box<dyn std::error::Error>> {
        let sheet = "\
---
owo: mathmd/1
title: Budget
currency: EUR
---
# Monthly
income = 5000 // base
tax = income * 0.25
net = income - prev
net ÷ 2
";
        let res = evaluate_tab(sheet)?;
        assert_eq!(res.error_count, 0);
        assert_eq!(res.kpi.as_deref(), Some("1875"));
        assert_eq!(res.vars.get("net").map(String::as_str), Some("3750"));
        assert_eq!(
            res.frontmatter.as_ref().and_then(|f| f.title.as_deref()),
            Some("Budget")
        );

        // Unterminated / invalid frontmatter records line errors instead of aborting edit/get.
        let bad_fm = evaluate_tab("---\nowo: mathmd/99\n---\n1 + 1\n")?;
        assert_eq!(bad_fm.error_count, 1);
        assert_eq!(bad_fm.kpi.as_deref(), Some("2"));

        let unterminated = evaluate_tab("---\n1 + 2\n")?;
        assert_eq!(unterminated.error_count, 1);
        assert_eq!(unterminated.kpi.as_deref(), Some("3"));

        let prev_first = evaluate_tab("prev + 1")?;
        assert_eq!(prev_first.error_count, 1);

        // Exact nesting boundary: 64 nested parens succeed, 65 fail with ExprDepthExceeded.
        let exact_depth = format!("{}1{}", "(".repeat(MAX_EXPR_DEPTH), ")".repeat(MAX_EXPR_DEPTH));
        let ok_depth = evaluate_tab(&exact_depth)?;
        assert_eq!(ok_depth.error_count, 0);
        assert_eq!(ok_depth.kpi.as_deref(), Some("1"));

        let over_depth = format!(
            "{}1{}",
            "(".repeat(MAX_EXPR_DEPTH + 1),
            ")".repeat(MAX_EXPR_DEPTH + 1)
        );
        let err_depth = evaluate_tab(&over_depth)?;
        assert_eq!(err_depth.error_count, 1);

        // Step budget cap prevents runaway evaluation even within MAX_TAB_BYTES & MAX_TAB_LINES.
        let line = format!("1{}", "+1".repeat(80));
        let huge_steps = vec![line.as_str(); 250].join("\n");
        assert!(huge_steps.len() <= MAX_TAB_BYTES);
        let step_err = evaluate_tab(&huge_steps);
        assert_eq!(
            step_err,
            Err(CoreError::EvalStepBudgetExceeded {
                max_steps: MAX_EVAL_STEPS_PER_TAB
            })
        );

        let mut mask = TabLineBitset::empty();
        assert!(mask.set(0));
        assert!(mask.set(511));
        assert!(!mask.set(512));
        assert_eq!(mask.count_ones(), 2);
        Ok(())
    }

    #[test]
    fn counterexample_1_payload_line_and_frame_boundaries() -> Result<(), Box<dyn std::error::Error>> {
        let mut svc = CalcService::new(SimWorkbookStore::new());
        let _ = svc
            .dispatch_call(&make_call("workbook_open", json!({"id": "scratch"}), None))
            .map_err(|e| format!("{e:?}"))?;

        // Quote-heavy exact 65_536-byte tab succeeds AND both edit & get fit inside MAX_FRAME_BYTES!
        let quote_heavy = format!("// {}", "\"".repeat(MAX_TAB_BYTES - 3));
        assert_eq!(quote_heavy.len(), MAX_TAB_BYTES);
        let (ok_res, mutated) = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": quote_heavy, "expected_tab_rev": 0}),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        assert!(mutated);
        assert_eq!(ok_res.get("tab_rev"), Some(&json!(1)));
        let edit_frame = encode_frame(&Envelope::ResOk { id: 2, result: ok_res }, MAX_FRAME_BYTES)?;
        assert!(edit_frame.len() <= MAX_FRAME_BYTES + 4);

        let (got_heavy, _) = svc
            .dispatch_call(&make_call(
                "tab_get",
                json!({"wb_id": "scratch", "tab_id": "main"}),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        let get_frame = encode_frame(&Envelope::ResOk { id: 4, result: got_heavy }, MAX_FRAME_BYTES)?;
        assert!(get_frame.len() <= MAX_FRAME_BYTES + 4);

        let writes_before = svc.store().write_count();
        let over_bytes = format!("// {}", "a".repeat(MAX_TAB_BYTES - 2));
        assert_eq!(over_bytes.len(), MAX_TAB_BYTES + 1);
        let err = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": over_bytes, "expected_tab_rev": 1}),
                None,
            ))
            .err()
            .ok_or("65537-byte edit must fail closed")?;
        err.validate()?;
        assert_eq!(svc.store().write_count(), writes_before);
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("kind")).and_then(Value::as_str),
            Some("PayloadTooLarge")
        );

        let exact_lines = vec!["1"; MAX_TAB_LINES].join("\n");
        let (ok_lines, _) = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": exact_lines, "expected_tab_rev": 1}),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(ok_lines.get("tab_rev"), Some(&json!(2)));

        let writes_before_lines = svc.store().write_count();
        let over_lines = vec!["1"; MAX_TAB_LINES + 1].join("\n");
        let err_lines = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": over_lines, "expected_tab_rev": 2}),
                None,
            ))
            .err()
            .ok_or("513-line edit must fail closed")?;
        err_lines.validate()?;
        assert_eq!(svc.store().write_count(), writes_before_lines);
        assert_eq!(
            err_lines
                .data
                .as_ref()
                .and_then(|d| d.get("kind"))
                .and_then(Value::as_str),
            Some("LineLimitExceeded")
        );

        // calc.eval enforces identical caps fail-closed and avoids doubling trailing newlines.
        let text_511_with_nl = format!("{}\n", vec!["1"; MAX_TAB_LINES - 1].join("\n"));
        let (ok_512_eval, _) = svc
            .dispatch_call(&make_call(
                "eval",
                json!({"text": text_511_with_nl, "expr": "prev + 1"}),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(ok_512_eval.get("kpi"), Some(&json!("2")));

        let eval_over = svc
            .dispatch_call(&make_call("eval", json!({"text": over_bytes}), None))
            .err()
            .ok_or("65537-byte calc.eval must fail closed")?;
        eval_over.validate()?;
        assert_eq!(
            eval_over
                .data
                .as_ref()
                .and_then(|d| d.get("kind"))
                .and_then(Value::as_str),
            Some("PayloadTooLarge")
        );
        let eval_over_lines = svc
            .dispatch_call(&make_call("eval", json!({"text": over_lines}), None))
            .err()
            .ok_or("513-line calc.eval must fail closed")?;
        eval_over_lines.validate()?;
        assert_eq!(
            eval_over_lines
                .data
                .as_ref()
                .and_then(|d| d.get("kind"))
                .and_then(Value::as_str),
            Some("LineLimitExceeded")
        );
        Ok(())
    }

    #[test]
    fn counterexample_2_cas_and_idempotency() -> Result<(), Box<dyn std::error::Error>> {
        let mut svc = CalcService::new(SimWorkbookStore::new());
        let _ = svc
            .dispatch_call(&make_call("workbook_open", json!({"id": "scratch"}), None))
            .map_err(|e| format!("{e:?}"))?;
        let (res, _) = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": "x = 10\nprev + 5", "expected_tab_rev": 0}),
                Some("ik-edit-1"),
            ))
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(res.get("tab_rev"), Some(&json!(1)));
        let writes_after_commit = svc.store().write_count();

        // Identical retry via envelope idempotency_key replays cached result with 0 extra writes.
        let (replay, mutated) = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": "x = 10\nprev + 5", "expected_tab_rev": 0}),
                Some("ik-edit-1"),
            ))
            .map_err(|e| format!("{e:?}"))?;
        assert!(!mutated);
        assert_eq!(replay.get("tab_rev"), Some(&json!(1)));
        assert_eq!(svc.store().write_count(), writes_after_commit);

        // Reusing idempotency_key with different arguments fails closed with Conflict.
        let mismatch = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": "x = 999", "expected_tab_rev": 0}),
                Some("ik-edit-1"),
            ))
            .err()
            .ok_or("mismatched idempotency replay must fail closed")?;
        mismatch.validate()?;
        assert_eq!(mismatch.code, ErrorCode::Conflict);
        assert_eq!(svc.store().write_count(), writes_after_commit);

        // Stale expected_tab_rev fails closed with typed Conflict and 0 writes.
        let conflict = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({"wb_id": "scratch", "tab_id": "main", "text": "x = 99", "expected_tab_rev": 0}),
                Some("ik-edit-stale"),
            ))
            .err()
            .ok_or("stale expected_tab_rev must fail with Conflict")?;
        conflict.validate()?;
        assert_eq!(conflict.code, ErrorCode::Conflict);
        assert_eq!(
            conflict
                .data
                .as_ref()
                .and_then(|d| d.get("kind"))
                .and_then(Value::as_str),
            Some("Conflict")
        );
        assert_eq!(svc.store().write_count(), writes_after_commit);
        Ok(())
    }

    #[test]
    fn counterexample_3_sanitization_redaction_and_error_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let dirty = "π € ÷ \u{202E}\u{E0041}\x1b[31mred\x1b[0m\u{00AD}\u{061C}\u{200B}\u{2066}\u{FEFF}\u{034F}\u{2060}\u{E0100}\r\nnext";
        let clean_single = sanitize_single_line(dirty);
        assert_eq!(clean_single, "π € ÷ rednext");
        assert!(!contains_forbidden_control_or_bidi(&clean_single, false));

        let clean_multi = sanitize_multiline(dirty);
        assert_eq!(clean_multi, "π € ÷ red\nnext");
        assert!(!contains_forbidden_control_or_bidi(&clean_multi, true));

        let manifest = calc_ability_manifest();
        manifest.validate()?;
        assert_eq!(manifest.commands.len(), CALC_TOOL_NAMES.len());
        let edit_cmd = manifest
            .commands
            .iter()
            .find(|c| c.name == "calc.tab_edit")
            .ok_or("missing calc.tab_edit")?;
        assert_eq!(edit_cmd.redact_args()?, vec!["text".to_owned()]);
        let eval_cmd = manifest
            .commands
            .iter()
            .find(|c| c.name == "calc.eval")
            .ok_or("missing calc.eval")?;
        assert_eq!(eval_cmd.journal_policy(), JournalPolicy::Skip);
        assert_eq!(
            eval_cmd.redact_args()?,
            vec!["text".to_owned(), "expr".to_owned()]
        );

        let mut svc = CalcService::new(SimWorkbookStore::new());
        let _ = svc
            .dispatch_call(&make_call(
                "workbook_open",
                json!({"id": "scratch", "title": "My \u{202E}\u{E0041}\x1b[31mSheet π € ÷\nLine2"}),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        let _ = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": "// € budget\nπ ÷ 2\nbad_\u{202E}\u{E0041}\x1b[31mvar",
                    "expected_tab_rev": 0
                }),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        let (got, _) = svc
            .dispatch_call(&make_call(
                "tab_get",
                json!({"wb_id": "scratch", "tab_id": "main"}),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(
            got.get("content_trust").and_then(Value::as_str),
            Some(CONTENT_TRUST_UNTRUSTED_DATA)
        );
        let got_val = Value::Object(got);
        assert_json_strings_sanitized(&got_val, None);
        let src_out = got_val["source_text"].as_str().ok_or("missing source_text")?;
        assert!(src_out.contains('π') && src_out.contains('€') && src_out.contains('÷'));

        // StateTable calc.status stays <= 4 KiB and every decoded string leaf is sanitized.
        let state = svc.build_status_state_publish()?;
        assert_eq!(state.summary_state, Some(SummaryState::Alert));
        let state_bytes = serde_json::to_vec(&state.payload)?;
        assert!(state_bytes.len() <= MAX_STATE_PAYLOAD_BYTES);
        assert_json_strings_sanitized(&Value::Object(state.payload), None);

        // Unbounded 2 KiB invalid wb_id, oversized title, and unknown args produce valid <= 1024 B ErrorObjects with zero sentinel echo.
        let huge_id = format!("secret_salary_998877_{}", "x".repeat(2048));
        let bad_id_err = svc
            .dispatch_call(&make_call("status", json!({"wb_id": huge_id}), None))
            .err()
            .ok_or("2 KiB wb_id must fail closed")?;
        bad_id_err.validate()?;
        assert!(!bad_id_err.message.contains("secret_salary_998877"));

        let huge_title = "T".repeat(300);
        let bad_title_err = svc
            .dispatch_call(&make_call(
                "workbook_open",
                json!({"id": "scratch2", "title": huge_title}),
                None,
            ))
            .err()
            .ok_or(">256 char title must fail closed")?;
        bad_title_err.validate()?;
        assert_eq!(bad_title_err.code, ErrorCode::InvalidParams);

        for action in ["status", "workbook_open", "tab_get", "tab_edit", "eval"] {
            let unknown_err = svc
                .dispatch_call(&make_call(action, json!({"bogus_arg": 1}), None))
                .err()
                .ok_or_else(|| format!("unknown arg on {action} must fail closed"))?;
            unknown_err.validate()?;
            assert_eq!(unknown_err.code, ErrorCode::InvalidParams);
        }

        // Unterminated frontmatter draft commits cleanly and sets Alert state without raw secret echo.
        let (draft_res, _) = svc
            .dispatch_call(&make_call(
                "tab_edit",
                json!({
                    "wb_id": "scratch",
                    "tab_id": "main",
                    "text": format!("---\nsecret_salary_998877 {}\n", "z".repeat(2048)),
                    "expected_tab_rev": 1
                }),
                None,
            ))
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(draft_res.get("error_count"), Some(&json!(2)));
        let draft_str = serde_json::to_string(&draft_res)?;
        assert!(!draft_str.contains("secret_salary_998877"));
        Ok(())
    }

    #[test]
    fn counterexample_4_ephemeral_eval_zero_mutations() -> Result<(), Box<dyn std::error::Error>> {
        let mut svc = CalcService::new(SimWorkbookStore::new());
        let _ = svc
            .dispatch_call(&make_call("workbook_open", json!({"id": "scratch"}), None))
            .map_err(|e| format!("{e:?}"))?;
        let writes_before = svc.store().write_count();
        for _ in 0..5 {
            let (res, mutated) = svc
                .dispatch_call(&make_call(
                    "eval",
                    json!({"text": "a = 0.1 + 0.2", "expr": "prev * 10"}),
                    None,
                ))
                .map_err(|e| format!("{e:?}"))?;
            assert!(!mutated);
            assert_eq!(res.get("ephemeral"), Some(&json!(true)));
            assert_eq!(res.get("kpi"), Some(&json!("3")));
        }
        assert_eq!(svc.store().write_count(), writes_before);
        let (status, _) = svc
            .dispatch_call(&make_call("status", json!({}), None))
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(status.get("tab_rev"), Some(&json!(0)));
        Ok(())
    }

    #[test]
    fn sim_workbook_store_is_bit_deterministic() -> Result<(), Box<dyn std::error::Error>> {
        fn replay() -> Result<(Vec<Value>, u64, usize), Box<dyn std::error::Error>> {
            let mut svc = CalcService::new(SimWorkbookStore::new());
            let mut outputs = Vec::new();
            for call in [
                make_call("workbook_open", json!({"id": "budget", "title": "Q1"}), None),
                make_call(
                    "tab_edit",
                    json!({"wb_id": "budget", "tab_id": "main", "text": "rev = 1200.50\ncost = 300.25\nrev - cost", "expected_tab_rev": 0}),
                    Some("k1"),
                ),
                make_call(
                    "tab_edit",
                    json!({"wb_id": "budget", "tab_id": "main", "text": "rev = 1200.50\ncost = 300.25\nrev - cost", "expected_tab_rev": 0}),
                    Some("k1"),
                ),
                make_call("tab_get", json!({"wb_id": "budget", "tab_id": "main"}), None),
                make_call("status", json!({"wb_id": "budget"}), None),
            ] {
                let (res, _) = svc.dispatch_call(&call).map_err(|e| format!("{e:?}"))?;
                outputs.push(Value::Object(res));
            }
            let writes = svc.store().write_count();
            let revs = svc.store().revision_count();
            Ok((outputs, writes, revs))
        }

        let run_a = replay()?;
        let run_b = replay()?;
        assert_eq!(run_a, run_b);
        assert_eq!(run_a.1, 2);
        assert_eq!(run_a.2, 1);
        Ok(())
    }

    #[test]
    fn hardened_store_persists_mirrors_0600_enforces_revisions_and_refuses_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempCalcDir::new("hardened")?;
        let wb_id = WorkbookId::parse("scratch")?;
        let tab_id = TabId::parse("main")?;
        let slug = ManagedSlug::parse("main")?;

        // Identifier and LinkedRepo path validation boundaries.
        assert!(WorkbookId::parse("../escape").is_err());
        assert!(ManagedSlug::parse("bad/slug").is_err());
        assert!(ValidatedRepoPath::parse(Path::new("relative/sheet.mmd")).is_err());
        assert!(ValidatedRepoPath::parse(Path::new("/tmp/../escape.mmd")).is_err());
        assert!(ValidatedRepoPath::parse(Path::new("/tmp/not_math.txt")).is_err());
        assert!(ValidatedRepoPath::parse(Path::new("/tmp/valid.math.md")).is_ok());

        let mirror_path = {
            let mut store = HardenedWorkbookStore::open(dir.path())?;
            let open = store.open_or_create_workbook(&wb_id, Some("Scratch"))?;
            assert!(open.created);

            let mirror = managed_mirror_path(store.workbooks_dir(), &wb_id, &slug);
            assert!(mirror.is_file());
            let mode = fs::metadata(&mirror)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            // Commit 30 revisions -> pruned to MAX_TAB_REVISIONS (25).
            for rev in 0..30u64 {
                let text = format!("x = {rev}\nprev + 1\n");
                let out = store.edit_tab_cas(&wb_id, &tab_id, &text, rev)?;
                assert_eq!(out.tab.tab_rev, rev + 1);
                assert_eq!(fs::read_to_string(&mirror)?, text);
            }
            assert_eq!(store.tab_revision_count(&wb_id, &tab_id)?, MAX_TAB_REVISIONS);

            // Plant symlink at mirror path -> edit fails closed and rolls back SQLite cleanly!
            fs::remove_file(&mirror)?;
            let target = dir.path().join("outside.txt");
            fs::write(&target, b"victim")?;
            symlink(&target, &mirror)?;
            let err = store.edit_tab_cas(&wb_id, &tab_id, "x = 999\n", 30);
            assert!(matches!(err, Err(StoreError::SymlinkRefused(_))));
            assert_eq!(fs::read_to_string(&target)?, "victim");
            let current = store
                .get_tab(&wb_id, &tab_id)?
                .ok_or("tab vanished after rolled-back symlink edit")?;
            assert_eq!(current.tab_rev, 30);

            // Remove planted symlink before verifying persistence across reopen.
            fs::remove_file(&mirror)?;
            mirror
        };

        // Reopen persisted HardenedDb cleanly and verify calc.eval performs 0 store writes.
        let reopened = HardenedWorkbookStore::open(dir.path())?;
        let persisted = reopened
            .get_tab(&wb_id, &tab_id)?
            .ok_or("tab missing after reopen")?;
        assert_eq!(persisted.tab_rev, 30);
        assert_eq!(persisted.source_text, "x = 29\nprev + 1\n");
        assert!(!mirror_path.exists());

        let mut svc = CalcService::new(reopened);
        let writes_before = svc.store().write_count();
        let _ = svc
            .dispatch_call(&make_call("eval", json!({"expr": "40 + 2"}), None))
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(svc.store().write_count(), writes_before);
        Ok(())
    }

    #[test]
    fn hardened_store_enforces_4mib_global_fifo_revision_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempCalcDir::new("rev-budget")?;
        let mut store = HardenedWorkbookStore::open(dir.path())?;
        let tab_id = TabId::parse("main")?;
        let payload = format!("// {}", "a".repeat(MAX_TAB_BYTES - 3));
        assert_eq!(payload.len(), MAX_TAB_BYTES);

        // Write 70 × 64 KiB (~4.48 MiB > 4 MiB) across 4 workbooks -> global byte cap holds
        // and earliest workbook revisions are evicted first (monotonic rowid FIFO).
        for wb_idx in 0..4u32 {
            let wb = WorkbookId::parse(&format!("wb{wb_idx}"))?;
            let _ = store.open_or_create_workbook(&wb, None)?;
            let count = if wb_idx < 3 { 20u64 } else { 10u64 };
            for rev in 0..count {
                let _ = store.edit_tab_cas(&wb, &tab_id, &payload, rev)?;
            }
        }
        assert!(store.total_revision_bytes()? <= MAX_TAB_REVISIONS_BYTES);
        // Newest workbook (`wb3`, 10 revisions) must stay intact while oldest (`wb0`) was evicted.
        assert_eq!(store.tab_revision_count(&WorkbookId::parse("wb3")?, &tab_id)?, 10);
        assert!(store.tab_revision_count(&WorkbookId::parse("wb0")?, &tab_id)? < 20);
        Ok(())
    }
}
