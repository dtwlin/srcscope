//! Rendering for the AI side/bottom panel, Model Picker, informed ConfirmAiSend dialog,
//! and unified single-scrollable Settings modal.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use super::app::ai::ModelPickerRow;
use super::app::settings::SettingField;
use super::app::{App, Focus, HitTarget, Overlay, Region};
use super::render::{centered, clip, pane_block, spinner, title_style};
use super::scrollbar::{ScrollbarId, ScrollbarMetrics, draw_scrollbar};
use crate::config::ApiKeySource;
use crate::text;

/// Draws `AiPanel` (right split on `>= 86` cols, bottom dock on `< 86` cols, or zoomed).
pub(super) fn draw_ai_panel(f: &mut Frame, app: &mut App, area: Rect, hits: &mut Vec<Region>) {
    let focused = app.focus == Focus::Ai && app.overlay.is_none() && app.prompt.is_none();
    let input_active = focused && app.ai.input_focused;
    let t = &app.theme;
    let model_label = text::sanitize_inline(app.ai.active_model_label());
    let badge = format!(" [{model_label}] ");
    let title_spans = vec![
        Span::styled(" AI ", title_style(t, focused)),
        Span::styled(badge.clone(), if focused { t.info.add_modifier(Modifier::BOLD) } else { t.dim }),
    ];
    let right_hint = if app.ai.busy {
        Some(Line::from(Span::styled(format!(" {} {} ", spinner(), app.ai.busy_label), t.info)))
    } else if app.ai.last_from_cache {
        Some(Line::from(Span::styled(" cached ", t.dim)))
    } else {
        None
    };
    let bottom_hint = if input_active {
        " Enter:send  Esc:cancel  Paste:ok "
    } else if app.ai.busy {
        " Esc:cancel  k/j:scroll  G:follow "
    } else {
        " Space+q:ask  r:regen  m:model  c:clear  S:cfg  q:close "
    };
    let block = pane_block(t, title_spans, right_hint, focused)
        .title_bottom(Line::from(Span::styled(clip(bottom_hint, area.width.saturating_sub(2) as usize), t.dim)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    hits.push(Region::new(area, HitTarget::AiFrame));
    // Clickable `[model]` badge in the top border (starts right after `┌ AI ` = offset 5).
    let badge_x = area.x.saturating_add(5);
    let badge_w = text::line_width(&badge, 4) as u16;
    let badge_rect = Rect::new(badge_x, area.y, badge_w, 1).intersection(area);
    if !badge_rect.is_empty() {
        hits.push(Region::new(badge_rect, HitTarget::AiModelBadge));
    }
    if inner.width < 4 || inner.height < 2 {
        return;
    }

    // Reserve 1 row at the bottom for the inline `Space q` input box when height >= 4.
    let (body_area, input_area) = if inner.height >= 4 {
        let [b, inp] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
        (b, Some(inp))
    } else {
        (inner, None)
    };

    let w = (body_area.width as usize).saturating_sub(1).max(1);
    let mut header_lines: Vec<Line<'static>> = Vec::new();
    if let Some(thread) = &app.ai.thread {
        let m = &thread.context.manifest;
        header_lines.push(Line::from(Span::styled(
            clip(&format!("Anchored: {}", text::sanitize_inline(&m.anchor)), w),
            t.info.add_modifier(Modifier::BOLD),
        )));
        let mut meta = m.summary_line();
        if m.redacted_secrets > 0 {
            meta.push_str(&format!(" · {} redacted", m.redacted_secrets));
        }
        if m.denylisted_skipped > 0 {
            meta.push_str(&format!(" · {} skipped", m.denylisted_skipped));
        }
        header_lines.push(Line::from(Span::styled(clip(&meta, w), t.dim)));
        header_lines.push(Line::from(Span::styled("─".repeat(w.min(120)), t.dim)));
    }

    let md = app.ai.transcript_markdown();
    let theme_gen = app.theme_gen;
    let theme = app.theme.clone();
    let streaming = app.ai.busy;
    let md_line_count = if md.is_empty() { 0 } else { app.ai.markdown.update(&md, w, theme_gen, &theme, streaming) };
    let t = &app.theme;

    let mut welcome_lines: Vec<Line<'static>> = Vec::new();
    let use_welcome = md_line_count == 0 && !app.ai.busy && app.ai.streaming_error.is_none();
    if use_welcome {
        if app.cfg.ai.key_source() == ApiKeySource::Missing || app.ai.active_model.is_none() {
            welcome_lines.push(Line::default());
            welcome_lines.push(Line::from(Span::styled(clip("Gemini AI is not configured yet.", w), t.base)));
            welcome_lines.push(Line::from(Span::styled(
                clip("Press S to configure Gemini API key / model", w),
                t.info.add_modifier(Modifier::BOLD),
            )));
            welcome_lines
                .push(Line::from(Span::styled(clip("Or set GEMINI_API_KEY and press m to pick a model.", w), t.dim)));
        } else {
            welcome_lines.push(Line::default());
            welcome_lines.push(Line::from(Span::styled(clip("ge / Space a  Explain symbol or selection", w), t.dim)));
            welcome_lines.push(Line::from(Span::styled(clip("Space A       Explain current file", w), t.dim)));
            welcome_lines.push(Line::from(Span::styled(clip("Space q       Ask a question", w), t.dim)));
            welcome_lines.push(Line::from(Span::styled(clip("m / Space m   Switch Gemini model", w), t.dim)));
        }
    }

    let mut footer_lines: Vec<Line<'static>> = Vec::new();
    if app.ai.busy && app.ai.streaming_thinking {
        footer_lines
            .push(Line::from(Span::styled(format!("{} Thinking…", spinner()), t.info.add_modifier(Modifier::ITALIC))));
    } else if app.ai.busy && app.ai.streaming_text.is_empty() {
        footer_lines.push(Line::from(Span::styled(format!("{} {}", spinner(), app.ai.busy_label), t.info)));
    }
    if let Some(warn) = &app.ai.streaming_warning {
        footer_lines.push(Line::from(Span::styled(clip(warn, w), t.warn.add_modifier(Modifier::BOLD))));
    }
    if let Some(err) = &app.ai.streaming_error {
        footer_lines.push(Line::from(Span::styled(clip(&format!("Error: {err}"), w), t.error)));
    }

    let body_count = if use_welcome { welcome_lines.len() } else { md_line_count };
    let total_lines = header_lines.len() + body_count + footer_lines.len();

    let vh = body_area.height as usize;
    let max_scroll = total_lines.saturating_sub(vh);
    if app.ai.stick_bottom {
        app.ai.scroll = max_scroll;
    } else {
        app.ai.scroll = app.ai.scroll.min(max_scroll);
    }
    hits.push(Region::new(body_area, HitTarget::AiBody { max_scroll }));

    // Slice ONLY the visible viewport window directly from cached blocks (zero full-transcript clone).
    let mut visible: Vec<Line<'static>> = Vec::with_capacity(vh);
    let mut skip = app.ai.scroll;
    // 1. Header segment
    if visible.len() < vh {
        if skip >= header_lines.len() {
            skip -= header_lines.len();
        } else {
            let take = (vh - visible.len()).min(header_lines.len() - skip);
            visible.extend(header_lines[skip..skip + take].iter().cloned());
            skip = 0;
        }
    }
    // 2. Body segment (welcome placeholder or incremental Markdown blocks)
    if visible.len() < vh {
        if skip >= body_count {
            skip -= body_count;
        } else {
            let take = (vh - visible.len()).min(body_count - skip);
            if use_welcome {
                visible.extend(welcome_lines[skip..skip + take].iter().cloned());
            } else {
                app.ai.markdown.slice_into(skip, take, &mut visible);
            }
            skip = 0;
        }
    }
    // 3. Footer segment
    if visible.len() < vh && skip < footer_lines.len() {
        let take = (vh - visible.len()).min(footer_lines.len() - skip);
        visible.extend(footer_lines[skip..skip + take].iter().cloned());
    }
    let t = &app.theme;
    if app.ai.busy && !app.ai.stick_bottom && !visible.is_empty() {
        let last = visible.len() - 1;
        visible[last] = Line::from(Span::styled(clip("↓ Streaming… (press G to follow)", w), t.info));
    }
    let text_area = Rect::new(body_area.x, body_area.y, w as u16, body_area.height);
    f.render_widget(Paragraph::new(visible), text_area);
    if let Some(m) = ScrollbarMetrics::compute(app.cfg.ui.scrollbars, body_area, total_lines, vh, app.ai.scroll) {
        let id = ScrollbarId::Ai;
        draw_scrollbar(f, t, t.base, id, m, app.is_dragging_scrollbar(id), hits);
    }

    if let Some(inp_rect) = input_area {
        hits.push(Region::new(inp_rect, HitTarget::AiInput));
        let prefix = if input_active { "> " } else { "Ask> " };
        let pw = text::line_width(prefix, 4);
        let avail = (inp_rect.width as usize).saturating_sub(pw).max(1);
        if input_active {
            let (vis, cur_x) = app.ai.input.visible(avail, false);
            let line = Line::from(vec![
                Span::styled(prefix, t.info.add_modifier(Modifier::BOLD)),
                Span::styled(vis, t.status),
            ]);
            f.render_widget(Paragraph::new(line).style(t.status), inp_rect);
            f.set_cursor_position((inp_rect.x + (pw + cur_x) as u16, inp_rect.y));
        } else {
            let placeholder = if let Some(thread) = &app.ai.thread {
                format!("follow up on {} (Space q)", thread.context.manifest.anchor)
            } else {
                "ask about cursor/selection (Space q)".into()
            };
            let line = Line::from(vec![Span::styled(prefix, t.dim), Span::styled(clip(&placeholder, avail), t.dim)]);
            f.render_widget(Paragraph::new(line), inp_rect);
        }
    }
}

/// Draws `Overlay::ModelPicker` (`Space m`, `AiPanel m`, `:model`, or from Settings).
pub(super) fn draw_model_picker(f: &mut Frame, app: &mut App, area: Rect, hits: &mut Vec<Region>) {
    let scrollbars_on = app.cfg.ui.scrollbars;
    let sb_active = app.is_dragging_scrollbar(ScrollbarId::ModelPicker);
    let Some(Overlay::ModelPicker(mp)) = &mut app.overlay else { return };
    let t = &app.theme;
    let w = 86.min(area.width.saturating_sub(4)).max(36);
    let h = 24.min(area.height.saturating_sub(4)).max(8);
    let r = centered(area, w, h);
    f.render_widget(Clear, r);
    hits.push(Region::new(r, HitTarget::ModelPickerFrame));

    let refresh_label =
        if app.ai.models_busy { format!(" {} Refreshing… ", spinner()) } else { " [Ctrl-r:Refresh] ".into() };
    let block = pane_block(
        t,
        vec![Span::styled(" Select Gemini Model ", t.title_focus)],
        Some(Line::from(Span::styled(refresh_label.clone(), t.info))),
        true,
    )
    .style(t.popup)
    .title_bottom(Line::from(Span::styled(" type:filter/custom  ↑/↓:move  Enter:select  Esc:cancel ", t.dim)));
    let inner = block.inner(r);
    f.render_widget(block, r);

    let rw = text::line_width(&refresh_label, 4) as u16;
    let rx = r.x.saturating_add(r.width.saturating_sub(rw + 1));
    let rrect = Rect::new(rx, r.y, rw, 1).intersection(r);
    if !rrect.is_empty() {
        hits.push(Region::new(rrect, HitTarget::ModelPickerRefresh));
    }
    if inner.height < 3 || inner.width < 10 {
        return;
    }

    let [filter_rect, sep_rect, list_rect] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(1)]).areas(inner);
    let prefix = "Filter / model ID> ";
    let pw = text::line_width(prefix, 4);
    let avail = (filter_rect.width as usize).saturating_sub(pw).max(1);
    let (vis, cur_x) = mp.filter.visible(avail, false);
    f.render_widget(
        Paragraph::new(Line::from(vec![Span::styled(prefix, t.info), Span::styled(vis, t.popup)])),
        filter_rect,
    );
    f.set_cursor_position((filter_rect.x + (pw + cur_x) as u16, filter_rect.y));
    f.render_widget(Paragraph::new("─".repeat(sep_rect.width as usize)).style(t.dim), sep_rect);

    let models = app.ai.models_cache.as_deref().unwrap_or(&[]);
    let rows = mp.filtered_rows(models);
    if rows.is_empty() {
        let msg = if app.ai.models_busy {
            format!("{} Fetching /v1beta/models…", spinner())
        } else if let Some(err) = &app.ai.models_error {
            err.to_string()
        } else {
            "No models loaded. Type a model ID directly and press Enter.".into()
        };
        f.render_widget(Paragraph::new(clip(&msg, list_rect.width as usize)).style(t.dim), list_rect);
        return;
    }
    let vh = list_rect.height as usize;
    mp.sel = mp.sel.min(rows.len() - 1);
    if !mp.manual_scroll {
        if mp.sel < mp.scroll {
            mp.scroll = mp.sel;
        } else if mp.sel >= mp.scroll + vh {
            mp.scroll = mp.sel + 1 - vh;
        }
    }
    mp.scroll = mp.scroll.min(rows.len().saturating_sub(vh));
    hits.push(Region::new(list_rect, HitTarget::ModelPickerList { first: mp.scroll }));

    let sb = ScrollbarMetrics::compute(scrollbars_on, list_rect, rows.len(), vh, mp.scroll);
    let active = app.ai.active_model.as_deref();
    let iw = (list_rect.width as usize).saturating_sub(usize::from(sb.is_some()));
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(vh);
    for (idx, row) in rows.iter().enumerate().skip(mp.scroll).take(vh) {
        let selected = idx == mp.sel;
        let st = if selected { t.list_selected } else { t.popup };
        let line_text = match row {
            ModelPickerRow::Model(m) => {
                let mark = if active == Some(m.id.as_str()) { "● " } else { "  " };
                let limits = m.limits_label();
                if limits.is_empty() {
                    format!("{mark}{}  ({})", m.id, m.display_name)
                } else {
                    format!("{mark}{}  —  {}  [{}]", m.id, m.display_name, limits)
                }
            }
            ModelPickerRow::Custom(id) => format!("+ Use custom model ID: {}", text::sanitize_inline(id)),
        };
        lines.push(Line::from(Span::styled(clip(&line_text, iw), st)));
    }
    let text_area = Rect::new(list_rect.x, list_rect.y, iw as u16, list_rect.height);
    f.render_widget(Paragraph::new(lines), text_area);
    if let Some(m) = sb {
        draw_scrollbar(f, t, t.popup, ScrollbarId::ModelPicker, m, sb_active, hits);
    }
}

/// Draws `Overlay::ConfirmAiSend` embedding the real Context Manifest.
pub(super) fn draw_confirm_ai_send(f: &mut Frame, app: &App, area: Rect, hits: &mut Vec<Region>) {
    let Some(Overlay::ConfirmAiSend(c)) = &app.overlay else { return };
    let t = &app.theme;
    let manifest_rows = c.manifest.entries.len().min(8);
    let h = (manifest_rows as u16 + 10).min(area.height.saturating_sub(2)).max(10);
    let w = 84.min(area.width.saturating_sub(4)).max(36);
    let r = centered(area, w, h);
    f.render_widget(Clear, r);
    hits.push(Region::new(r, HitTarget::ConfirmAiFrame));

    let block = pane_block(t, vec![Span::styled(" Confirm Remote AI Send ", t.warn)], None, true)
        .style(t.popup)
        .title_bottom(Line::from(Span::styled(" y:Always for repo  o:This session  n/Esc:Cancel ", t.dim)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    if inner.height < 4 {
        return;
    }
    let iw = inner.width as usize;
    let [body_rect, btn_rect] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);

    let mut lines: Vec<Line<'static>> = vec![
        Line::from(Span::styled(
            clip(
                &format!(
                    "Send redacted context ({}) to {} [{}]?",
                    c.mode.label(),
                    text::sanitize_inline(&c.host),
                    text::sanitize_inline(&c.model)
                ),
                iw,
            ),
            t.popup.add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            clip(
                &format!(
                    "Repo: {}  ·  {}",
                    text::sanitize_inline(&app.root.display().to_string()),
                    c.manifest.summary_line()
                ),
                iw,
            ),
            t.dim,
        )),
        Line::from(Span::styled(
            clip(
                &format!(
                    "Redacted secrets: {}  ·  Denylisted skipped: {}  ·  Git history: excluded",
                    c.manifest.redacted_secrets, c.manifest.denylisted_skipped
                ),
                iw,
            ),
            if c.manifest.redacted_secrets > 0 { t.warn } else { t.info },
        )),
        Line::from(Span::styled("─".repeat(iw.min(120)), t.dim)),
    ];
    for e in c.manifest.entries.iter().take(manifest_rows) {
        let mut row = format!("  {:<14} {}", e.label, text::sanitize_inline(&e.location));
        if !e.provenance.is_empty() {
            row.push_str(&format!(" ({})", e.provenance));
        }
        if e.truncated {
            row.push_str(" [truncated]");
        }
        lines.push(Line::from(Span::styled(clip(&row, iw), t.popup)));
    }
    if c.manifest.entries.len() > manifest_rows {
        lines.push(Line::from(Span::styled(format!("  … +{} more", c.manifest.entries.len() - manifest_rows), t.dim)));
    }
    f.render_widget(Paragraph::new(lines), body_rect);

    // Clickable button row.
    let b_always = " [y] Always ";
    let b_session = " [o] Session ";
    let b_cancel = " [n] Cancel ";
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(b_always, t.info.add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            Span::styled(b_session, t.popup.add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            Span::styled(b_cancel, t.dim),
        ])),
        btn_rect,
    );
    let mut x = btn_rect.x;
    for (label, target) in [
        (b_always, HitTarget::ConfirmAiAlways),
        (b_session, HitTarget::ConfirmAiSession),
        (b_cancel, HitTarget::ConfirmAiCancel),
    ] {
        let bw = text::line_width(label, 4) as u16;
        hits.push(Region::new(Rect::new(x, btn_rect.y, bw, 1).intersection(btn_rect), target));
        x = x.saturating_add(bw + 2);
    }
}

/// Draws `Overlay::Settings` — unified single-scrollable modal with draft Save/Cancel and
/// separated immediate Workspace State buttons.
pub(super) fn draw_settings_modal(f: &mut Frame, app: &mut App, area: Rect, hits: &mut Vec<Region>) {
    let trust_label = app.lsp.trust_status().label().to_string();
    let consent_label = match app.cfg.ai.effective_base_url() {
        Ok(u) => app.ai.consent.status_for(&app.root, &u).label().to_string(),
        Err(_) => "blocked (invalid base_url)".into(),
    };
    let cfg_label = app
        .config_path
        .as_ref()
        .map(|p| text::sanitize_inline(&p.display().to_string()))
        .unwrap_or_else(|| "(no config.toml path)".into());
    let scrollbars_on = app.cfg.ui.scrollbars;
    let sb_active = app.is_dragging_scrollbar(ScrollbarId::Settings);
    let Some(Overlay::Settings(s)) = &mut app.overlay else { return };
    let t = &app.theme;
    let w = 92.min(area.width.saturating_sub(4)).max(36);
    let h = 30.min(area.height.saturating_sub(2)).max(12);
    let r = centered(area, w, h);
    f.render_widget(Clear, r);
    hits.push(Region::new(r, HitTarget::SettingsFrame));

    let hint = if s.editing {
        " Editing — Enter/Esc:done  Paste:ok  Ctrl-s:Save & Apply "
    } else {
        " j/k/Tab:move  Enter/Space:edit/toggle  h/l:cycle  Ctrl-s:Save  Esc:Cancel "
    };
    let block = pane_block(t, vec![Span::styled(" Settings ", t.title_focus)], None, true)
        .style(t.popup)
        .title_bottom(Line::from(Span::styled(clip(hint, w.saturating_sub(2) as usize), t.dim)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    if inner.height < 5 || inner.width < 16 {
        return;
    }

    let [path_rect, list_rect, status_rect, btn_rect] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1), Constraint::Length(1), Constraint::Length(1)])
            .areas(inner);
    let iw = inner.width as usize;
    f.render_widget(Paragraph::new(clip(&format!("File: {cfg_label} (0600)"), iw)).style(t.dim), path_rect);

    // Build visual lines (section headers + selectable field rows), remembering visual index of `s.sel`.
    enum VRow {
        Header(&'static str),
        Field(usize, SettingField),
    }
    let mut vrows: Vec<VRow> = Vec::with_capacity(SettingField::ALL.len() + 6);
    let mut sel_vidx = 0usize;
    for (idx, &field) in SettingField::ALL.iter().enumerate() {
        if let Some(sec) = field.section_before() {
            vrows.push(VRow::Header(sec));
        }
        if idx == s.sel {
            sel_vidx = vrows.len();
        }
        vrows.push(VRow::Field(idx, field));
    }

    let vh = list_rect.height as usize;
    if !s.manual_scroll {
        if sel_vidx < s.scroll {
            s.scroll = sel_vidx.saturating_sub(1);
        } else if sel_vidx >= s.scroll + vh {
            s.scroll = sel_vidx + 1 - vh;
        }
    }
    let max_scroll = vrows.len().saturating_sub(vh);
    s.scroll = s.scroll.min(max_scroll);

    let sb = ScrollbarMetrics::compute(scrollbars_on, list_rect, vrows.len(), vh, s.scroll);
    let row_w = iw.saturating_sub(usize::from(sb.is_some()));
    let label_col = 25usize.min(row_w / 2);
    let val_col = row_w.saturating_sub(label_col + 2).max(6);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(vh);
    let mut cursor_pos: Option<(u16, u16)> = None;

    for (vis_i, vr) in vrows.iter().skip(s.scroll).take(vh).enumerate() {
        let y = list_rect.y + vis_i as u16;
        match vr {
            VRow::Header(sec) => {
                lines.push(Line::from(Span::styled(
                    clip(&format!("── {sec} ──"), row_w),
                    t.info.add_modifier(Modifier::BOLD),
                )));
            }
            VRow::Field(idx, field) => {
                let row_rect = Rect::new(list_rect.x, y, row_w as u16, 1);
                hits.push(Region::new(row_rect, HitTarget::SettingsRow { row: *idx }));
                let selected = *idx == s.sel;
                let base_st = if selected { t.list_selected } else { t.popup };
                let prefix = if selected { "▸ " } else { "  " };
                let lbl = format!("{prefix}{:<w$}", field.label(), w = label_col.saturating_sub(2));
                if selected
                    && s.editing
                    && let Some(inp) = s.active_input()
                {
                    let (vis, cx) = inp.visible(val_col, field.is_masked());
                    let edit_st = Style::default().patch(t.status);
                    lines.push(Line::from(vec![Span::styled(lbl, base_st), Span::styled(vis, edit_st)]));
                    cursor_pos = Some((list_rect.x + (label_col + cx) as u16, y));
                } else {
                    let val = s.display_value(*field, &trust_label, &consent_label);
                    lines
                        .push(Line::from(vec![Span::styled(lbl, base_st), Span::styled(clip(&val, val_col), base_st)]));
                }
            }
        }
    }
    let text_area = Rect::new(list_rect.x, list_rect.y, row_w as u16, list_rect.height);
    f.render_widget(Paragraph::new(lines), text_area);
    if let Some(m) = sb {
        draw_scrollbar(f, t, t.popup, ScrollbarId::Settings, m, sb_active, hits);
    }
    if let Some((cx, cy)) = cursor_pos {
        f.set_cursor_position((cx, cy));
    }

    if let Some(err) = &s.error {
        f.render_widget(Paragraph::new(clip(&format!("! {err}"), iw)).style(t.error), status_rect);
    } else if s.key_source == ApiKeySource::Env {
        f.render_widget(
            Paragraph::new(clip("Note: GEMINI_API_KEY env var overrides any saved [ai].api_key.", iw)).style(t.warn),
            status_rect,
        );
    } else {
        f.render_widget(Paragraph::new("─".repeat(iw.min(120))).style(t.dim), status_rect);
    }

    let b_save = " [Save & Apply (Ctrl-s)] ";
    let b_cancel = " [Cancel (Esc)] ";
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(b_save, t.info.add_modifier(Modifier::BOLD)),
            Span::raw("   "),
            Span::styled(b_cancel, t.dim),
        ])),
        btn_rect,
    );
    let sw = text::line_width(b_save, 4) as u16;
    hits.push(Region::new(Rect::new(btn_rect.x, btn_rect.y, sw, 1).intersection(btn_rect), HitTarget::SettingsSave));
    let cx = btn_rect.x.saturating_add(sw + 3);
    let cw = text::line_width(b_cancel, 4) as u16;
    hits.push(Region::new(Rect::new(cx, btn_rect.y, cw, 1).intersection(btn_rect), HitTarget::SettingsCancel));
}
