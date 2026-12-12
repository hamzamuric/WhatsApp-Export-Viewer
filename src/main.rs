mod audio;
mod datetime;
mod export;
mod links;
mod media;
mod parser;
mod search;

use std::{
    cell::{Cell, RefCell}, collections::HashMap, env, ops::Range, path::Path, rc::Rc, sync::Arc, time::Duration,
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    bubble::{Bubble, BubbleContent, BubbleVariant},
    button::{Button, ButtonVariants as _},
    calendar::{Calendar, CalendarEvent, CalendarState, Matcher},
    input::{Escape, Input, InputEvent, InputState},
    notification::Notification,
    message::{Message, MessageAlignment, MessageContent, MessageHeader},
    message_scroller::{MessageScroller, MessageScrollerState},
    popover::Popover,
    slider::{Slider, SliderEvent, SliderState},
    theme::Theme,
};
use gpui_kit::assets::IconName;
use gpui_kit::*;

use media::{ImageKind, MediaKind, MediaStore};
use parser::{ChatMessage, Content};

// ----------------------------------------------------------------- media ----

/// A decoded-on-demand image attachment with its pixel size.
struct LoadedImage {
    image: Arc<Image>,
    width: f32,
    height: f32,
}

/// Attachment access plus a cache of images that were already read.
struct Media {
    store: MediaStore,
    images: RefCell<HashMap<String, Option<Rc<LoadedImage>>>>,
    /// Voice-note lengths read from the file headers.
    durations: RefCell<HashMap<String, Option<Duration>>>,
    /// Progress sliders of the voice notes (created when first shown).
    sliders: RefCell<HashMap<String, (Entity<SliderState>, Subscription)>>,
    /// What to call each playable audio message in the player bar.
    titles: RefCell<HashMap<String, String>>,
    /// Set while the pointer is pressed on an image's Save button, so the
    /// click is not also taken as "open the image".
    save_press: Rc<Cell<bool>>,
}

impl Media {
    fn new(store: MediaStore) -> Self {
        Media {
            store,
            images: RefCell::new(HashMap::new()),
            durations: RefCell::new(HashMap::new()),
            sliders: RefCell::new(HashMap::new()),
            titles: RefCell::new(HashMap::new()),
            save_press: Rc::new(Cell::new(false)),
        }
    }

    fn set_title(&self, key: &str, title: String) {
        self.titles.borrow_mut().insert(key.to_string(), title);
    }

    fn title(&self, key: &str) -> String {
        self.titles.borrow().get(key).cloned().unwrap_or_else(|| "Audio".to_string())
    }

    /// Key identifying a voice note across exports.
    fn voice_key(&self, file: &str) -> String {
        format!("{:016x}:{file}", self.store.id())
    }

    fn voice_duration(&self, file: &str) -> Option<Duration> {
        if let Some(d) = self.durations.borrow().get(file) {
            return *d;
        }
        let d = self.store.read(file).ok().and_then(|b| audio::duration_hint(&b, file));
        self.durations.borrow_mut().insert(file.to_string(), d);
        d
    }

    /// The scrub bar of a voice note; dragging it seeks the playback.
    fn voice_slider(&self, file: &str, cx: &mut App) -> Entity<SliderState> {
        if let Some((state, _)) = self.sliders.borrow().get(file) {
            return state.clone();
        }
        let state = cx.new(|_| SliderState::new().min(0.).max(1.).step(0.001));
        let key = self.voice_key(file);
        let subscription = cx.subscribe(&state, move |_, event: &SliderEvent, _| {
            if let SliderEvent::Change(value) = event {
                audio::seek(&key, value.end());
            }
        });
        self.sliders.borrow_mut().insert(file.to_string(), (state.clone(), subscription));
        state
    }

    /// Image for inline display; `None` if missing or not decodable.
    fn image(&self, file: &str) -> Option<Rc<LoadedImage>> {
        if let Some(cached) = self.images.borrow().get(file) {
            return cached.clone();
        }
        let loaded = self.load_image(file).map(Rc::new);
        self.images.borrow_mut().insert(file.to_string(), loaded.clone());
        loaded
    }

    fn load_image(&self, file: &str) -> Option<LoadedImage> {
        let format = match media::image_format(file)? {
            ImageKind::Jpeg => ImageFormat::Jpeg,
            ImageKind::Png => ImageFormat::Png,
            ImageKind::Webp => ImageFormat::Webp,
            ImageKind::Gif => ImageFormat::Gif,
            ImageKind::Bmp => ImageFormat::Bmp,
            ImageKind::Tiff => ImageFormat::Tiff,
        };
        let bytes = self.store.read(file).ok()?;
        let size = imagesize::blob_size(&bytes).ok()?;
        let (width, height) = (size.width as f32, size.height as f32);
        if width < 1. || height < 1. {
            return None;
        }
        Some(LoadedImage { image: Arc::new(Image::from_bytes(format, bytes)), width, height })
    }
}

/// Scales `(w, h)` down to fit the box, keeping the aspect ratio.
fn fit(w: f32, h: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    let scale = (max_w / w).min(max_h / h).min(1.0);
    ((w * scale).max(1.0), (h * scale).max(1.0))
}

gpui_kit::actions!(wev, [OpenSearch, QuitApp]);

// ---------------------------------------------------------------- search ----

/// How the current search applies to one row.
struct Hl<'a> {
    needle: &'a [char],
    /// The row is the match the search is currently on.
    current: bool,
}

/// What the list needs to know to highlight matches while it renders.
struct SearchView {
    needle: Vec<char>,
    /// Row of the match the search is on.
    current_item: Option<usize>,
}

impl SearchView {
    fn hl(&self, index: usize) -> Option<Hl<'_>> {
        (!self.needle.is_empty())
            .then(|| Hl { needle: &self.needle, current: self.current_item == Some(index) })
    }
}

/// Look of a search match (yellow; orange on the current one).
fn search_style(current: bool) -> HighlightStyle {
    HighlightStyle {
        color: Some(hsla(0., 0., 0.08, 1.)),
        background_color: Some(if current {
            hsla(0.08, 1., 0.55, 1.)
        } else {
            hsla(0.14, 0.95, 0.6, 0.9)
        }),
        ..HighlightStyle::default()
    }
}

/// `text` with the search matches marked.
fn highlighted(text: &str, hl: Option<&Hl>) -> AnyElement {
    let plain = || text.to_string().into_any_element();
    let Some(hl) = hl else { return plain() };
    let ranges = search::ranges(text, hl.needle);
    if ranges.is_empty() {
        return plain();
    }
    let style = search_style(hl.current);
    StyledText::new(text.to_string())
        .with_highlights(ranges.into_iter().map(|r| (r, style)))
        .into_any_element()
}

/// Message text whose web links are underlined, shortened when long, and
/// open in the browser when clicked; search matches are marked as well.
fn rich_text(id: impl Into<ElementId>, text: &str, hl: Option<&Hl>) -> AnyElement {
    let linked = links::linkify(text);
    if linked.links.is_empty() {
        return highlighted(text, hl);
    }

    // Search matches are found in the original text; move them onto the
    // shortened one.
    let matches: Vec<Range<usize>> = hl
        .map(|hl| search::ranges(text, hl.needle))
        .unwrap_or_default()
        .into_iter()
        .map(|r| linked.map_range(r))
        .collect();
    let current = hl.is_some_and(|hl| hl.current);

    // Cut the text at every start and end of a link or match, and style each
    // piece by what covers it (the pieces never overlap, as the text layout needs).
    let mut cuts: Vec<usize> = linked
        .links
        .iter()
        .map(|l| &l.range)
        .chain(matches.iter())
        .flat_map(|r| [r.start, r.end])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();

    let mut marks: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let in_link = linked.links.iter().any(|l| l.range.start <= a && b <= l.range.end);
        let in_match = matches.iter().any(|m| m.start <= a && b <= m.end);
        if !in_link && !in_match {
            continue;
        }
        let mut style = if in_match { search_style(current) } else { HighlightStyle::default() };
        if in_link {
            style.underline = Some(UnderlineStyle { thickness: px(1.), color: None, wavy: false });
        }
        marks.push((a..b, style));
    }

    let ranges: Vec<Range<usize>> = linked.links.iter().map(|l| l.range.clone()).collect();
    let urls: Vec<String> = linked.links.iter().map(|l| l.url.clone()).collect();
    InteractiveText::new(id, StyledText::new(linked.text).with_highlights(marks))
        .on_click(ranges, move |i, _, cx| {
            if let Some(url) = urls.get(i) {
                cx.open_url(url);
            }
        })
        .into_any_element()
}

// ------------------------------------------------------------ list items ----

struct Attachment {
    kind: MediaKind,
    /// File name inside the zip.
    file: String,
    name: String,
    /// e.g. "17 pages".
    detail: Option<String>,
    caption: Option<String>,
}

enum Body {
    Text(String),
    /// Low-emphasis text: deleted messages, omitted media.
    Muted(String),
    Attachment(Attachment),
}

/// One row of the conversation list.
enum Item {
    /// Date separator.
    Day(String),
    /// Centered, low-emphasis line: system notices and calls.
    Notice(String),
    /// A chat bubble.
    Bubble {
        /// Sender name, only set on the first bubble of a run from someone else.
        sender: Option<String>,
        /// Sender name (always set; used for the player bar title).
        who: String,
        body: Body,
        time: String,
        you: bool,
        edited: bool,
        /// First bubble after a different sender / separator: add a little air.
        starts_run: bool,
    },
}

/// A calendar day and the list row of its date separator.
type DayRow = ((u32, u32, u32), usize);

fn build_items(messages: &[ChatMessage], me: &str) -> (Vec<Item>, Vec<DayRow>) {
    let mut items = Vec::with_capacity(messages.len() + messages.len() / 20);
    let mut days: Vec<DayRow> = Vec::new();
    let mut last_day = None;
    let mut last_sender: Option<&str> = None;

    for m in messages {
        let day = m.timestamp.day_key();
        if last_day != Some(day) {
            days.push((day, items.len()));
            items.push(Item::Day(m.timestamp.date_string()));
            last_day = Some(day);
            last_sender = None;
        }

        let sender = m.sender.as_deref();
        let who = sender.unwrap_or("");
        let time = m.timestamp.time_string();

        let body = match &m.content {
            Content::System(t) => {
                items.push(Item::Notice(t.clone()));
                last_sender = None;
                continue;
            }
            Content::Call { label, detail } => {
                let detail = if detail.is_empty() {
                    String::new()
                } else {
                    format!(" · {detail}")
                };
                items.push(Item::Notice(format!("{label}{detail} · {who} · {time}")));
                last_sender = None;
                continue;
            }
            Content::Text(t) => Body::Text(t.clone()),
            Content::Deleted => Body::Muted("This message was deleted".to_string()),
            Content::Placeholder(t) => Body::Muted(t.clone()),
            Content::Omitted { media, name } => Body::Muted(match name {
                Some(n) => format!("{n} · {media} omitted"),
                None => format!("{media} omitted"),
            }),
            Content::Attachment { name, file, detail, caption } => Body::Attachment(Attachment {
                kind: media::kind_of(file),
                file: file.clone(),
                name: name.clone(),
                detail: detail.clone(),
                caption: caption.clone(),
            }),
        };

        let you = sender == Some(me);
        let starts_run = last_sender != sender;
        items.push(Item::Bubble {
            sender: (!you && starts_run).then(|| who.to_string()),
            who: who.to_string(),
            starts_run,
            body,
            time,
            you,
            edited: m.edited,
        });
        last_sender = sender;
    }

    (items, days)
}

/// Text a row can be found by: message text, file names and captions.
fn search_text(item: &Item) -> Option<String> {
    let Item::Bubble { body, .. } = item else { return None };
    match body {
        Body::Text(t) => Some(t.clone()),
        Body::Attachment(a) => {
            let mut text = a.name.clone();
            if let Some(caption) = &a.caption {
                text.push('\n');
                text.push_str(caption);
            }
            Some(text)
        }
        Body::Muted(_) => None,
    }
}

// ------------------------------------------------------------- rendering ----

/// Compact bubble surface: less padding and line height than the default.
fn text_bubble(child: impl IntoElement) -> Bubble {
    Bubble::new()
        .content(BubbleContent::new().py(px(5.)).line_height(relative(1.4)))
        .child(child)
}

/// Copies the attachment to the Downloads folder on a worker thread and
/// reports the result in a notification.
fn save_attachment(store: MediaStore, file: String, window: &mut Window, cx: &mut App) {
    window
        .spawn(cx, async move |cx| {
            let result = cx
                .background_executor()
                .spawn(async move { store.save_to_downloads(&file) })
                .await;
            cx.update(|window, cx| match result {
                Ok(path) => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                    let folder = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned());
                    let message = match (name, folder) {
                        (Some(name), Some(folder)) => format!("{name} saved to {folder}"),
                        (Some(name), None) => format!("{name} saved"),
                        _ => "Saved".to_string(),
                    };
                    window.push_notification(Notification::success(message), cx);
                }
                Err(e) => {
                    window.push_notification(Notification::error(format!("Could not save: {e}")), cx);
                }
            })
            .ok();
        })
        .detach();
}

/// Small "Save" button for an attachment.
fn save_button(
    id: impl Into<ElementId>,
    store: &MediaStore,
    file: &str,
    press: Option<Rc<Cell<bool>>>,
) -> Button {
    let (store, file) = (store.clone(), file.to_string());
    Button::new(id)
        .label("Save")
        .outline()
        .compact()
        .on_click(move |_, window, cx| {
            // Only save: the click must not also reach the image underneath.
            cx.stop_propagation();
            if let Some(press) = press.clone() {
                // Forget the press once this click has been dispatched everywhere.
                window.defer(cx, move |_, _| press.set(false));
            }
            save_attachment(store.clone(), file.clone(), window, cx);
        })
}

fn clock(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// Voice note: play/pause button, scrubbable progress bar and time.
fn voice_bubble(
    index: usize,
    att: &Attachment,
    who: &str,
    time: &str,
    hl: Option<&Hl>,
    media: &Media,
    window: &mut Window,
    cx: &mut App,
) -> Bubble {
    let key = media.voice_key(&att.file);
    let is_voice = audio::is_opus(&att.file);
    media.set_title(
        &key,
        if is_voice { format!("Voice message · {who} · {time}") } else { format!("{} · {who}", att.name) },
    );
    let snap = audio::snapshot().filter(|s| s.key.as_deref() == Some(key.as_str()));
    let status = audio::status(&key);

    let duration = snap
        .as_ref()
        .map(|s| s.duration)
        .or_else(|| media.voice_duration(&att.file))
        .unwrap_or_default();
    let position = snap.as_ref().map(|s| s.position).unwrap_or_default();
    let playing = snap.as_ref().is_some_and(|s| s.playing);
    let fraction = if duration.is_zero() {
        0.0
    } else {
        (position.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0)
    };

    // Keep the slider in step with the playback (without echoing a seek).
    let slider = media.voice_slider(&att.file, cx);
    if (slider.read(cx).value().end() - fraction).abs() > 0.002 {
        slider.update(cx, |state, cx| state.set_value(fraction, window, cx));
    }

    let label = match status {
        audio::VoiceStatus::Loading => "Loading…".to_string(),
        audio::VoiceStatus::Failed => "Can't play".to_string(),
        _ if snap.is_some() => format!("{} / {}", clock(position), clock(duration)),
        _ if duration.is_zero() => "–:––".to_string(),
        _ => clock(duration),
    };

    let store = media.store.clone();
    let file = att.file.clone();
    let file_name = att.file.clone();
    let play = Button::new(("voice-play", index))
        .icon(if playing { IconName::Pause } else { IconName::Play })
        .outline()
        .compact()
        .on_click(move |_, _, _| {
            let (store, file) = (store.clone(), file.clone());
            if let Err(e) = audio::toggle(&key, &file_name, move || store.read(&file)) {
                eprintln!("wev: audio unavailable: {e}");
            }
        });

    let row = gpui_kit::div()
        .flex()
        .items_center()
        .gap_2()
        .min_w(px(230.))
        .child(play)
        .child(gpui_kit::div().flex_1().min_w(px(80.)).child(Slider::new(&slider).horizontal()))
        .child(gpui_kit::div().flex_none().whitespace_nowrap().text_xs().opacity(0.7).child(label))
        .child(save_button(("voice-save", index), &media.store, &att.file, None));

    // Named audio files (not voice notes) show their name above the player.
    let content = if is_voice {
        row.into_any_element()
    } else {
        gpui_kit::div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                gpui_kit::div()
                    .text_sm()
                    .max_w(px(260.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(highlighted(&att.name, hl)),
            )
            .child(row)
            .into_any_element()
    };

    text_bubble(content).with_variant(BubbleVariant::Muted)
}

/// Bubble for an attachment: images inline, everything else as a file card.
fn attachment_bubble(
    index: usize,
    att: &Attachment,
    who: &str,
    time: &str,
    hl: Option<&Hl>,
    media: &Media,
    window: &mut Window,
    cx: &mut App,
) -> Bubble {
    // Voice notes and other audio files play in the chat.
    if att.kind == MediaKind::Audio
        && audio::is_playable(&att.file)
        && media.store.size(&att.file).is_some()
    {
        return voice_bubble(index, att, who, time, hl, media, window, cx);
    }

    // Images and stickers are shown inline (click to open full size).
    if matches!(att.kind, MediaKind::Image | MediaKind::Sticker) {
        if let Some(loaded) = media.image(&att.file) {
            let sticker = att.kind == MediaKind::Sticker;
            let (max_w, max_h) = if sticker { (160., 160.) } else { (280., 320.) };
            let (w, h) = fit(loaded.width, loaded.height, max_w, max_h);

            let store = media.store.clone();
            let file = att.file.clone();
            let picture = gpui_kit::div()
                .id(("attachment-image", index))
                .flex_none()
                .w(px(w))
                .h(px(h))
                .rounded_lg()
                .overflow_hidden()
                .cursor_pointer()
                .on_click({
                    let press = media.save_press.clone();
                    move |_, _, _| {
                        if press.replace(false) {
                            return; // that click was on the Save button
                        }
                        media::open_attachment(store.clone(), file.clone());
                    }
                })
                .child(img(loaded.image.clone()).w(px(w)).h(px(h)).object_fit(ObjectFit::Cover));

            // "Save" appears in the corner while the pointer is over the image.
            let group = format!("image-{index}");
            let save = gpui_kit::div()
                .absolute()
                .top_1()
                .right_1()
                .invisible()
                .group_hover(group.clone(), |style| style.visible())
                .capture_any_mouse_down({
                    let press = media.save_press.clone();
                    move |_, _, _| press.set(true)
                })
                .child(save_button(
                    ("image-save", index),
                    &media.store,
                    &att.file,
                    Some(media.save_press.clone()),
                ));
            let picture = gpui_kit::div()
                .group(group)
                .relative()
                .flex_none()
                .w(px(w))
                .h(px(h))
                .child(picture)
                .child(save);

            let mut column = gpui_kit::div().flex().flex_col().gap_1().child(picture);
            if let (false, Some(caption)) = (sticker, &att.caption) {
                column = column.child(gpui_kit::div().px_2().pb_1().child(rich_text(("caption", index), caption, hl)));
            }

            return if sticker {
                Bubble::new().content(BubbleContent::new()).child(column).with_variant(BubbleVariant::Ghost)
            } else {
                Bubble::new()
                    .content(BubbleContent::new().p_1().line_height(relative(1.4)))
                    .child(column)
                    .with_variant(BubbleVariant::Muted)
            };
        }
    }

    // File card: icon, name, "detail · size", and an Open / Show button.
    let size = media.store.size(&att.file);
    let mut sub: Vec<String> = Vec::new();
    if let Some(d) = &att.detail {
        sub.push(d.clone());
    }
    match size {
        Some(bytes) => sub.push(media::format_size(bytes)),
        None => sub.push("Not included in this export".to_string()),
    }

    let info = gpui_kit::div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .child(
            gpui_kit::div()
                .text_sm()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(highlighted(&att.name, hl)),
        )
        .child(gpui_kit::div().text_xs().opacity(0.7).child(sub.join(" · ")));

    let mut card = gpui_kit::div()
        .flex()
        .items_center()
        .gap_3()
        .min_w(px(200.))
        .max_w(px(280.))
        .child(gpui_kit::div().flex_none().text_2xl().child(att.kind.icon()))
        .child(info);

    if size.is_some() {
        let store = media.store.clone();
        let file = att.file.clone();
        let label = if media::reveals_only(&att.file) { "Show" } else { "Open" };
        card = card
            .child(
                Button::new(("open-attachment", index))
                    .label(label)
                    .outline()
                    .compact()
                    .on_click({
                        let (store, file) = (store.clone(), file.clone());
                        move |_, _, _| media::open_attachment(store.clone(), file.clone())
                    }),
            )
            .child(save_button(("save-attachment", index), &store, &file, None));
    }

    let mut column = gpui_kit::div().flex().flex_col().gap_1().child(card);
    if let Some(caption) = &att.caption {
        column = column.child(gpui_kit::div().child(rich_text(("caption", index), caption, hl)));
    }

    text_bubble(column).with_variant(BubbleVariant::Muted)
}

fn render_item(
    index: usize,
    item: &Item,
    media: &Media,
    search: &SearchView,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    match item {
        Item::Day(label) => gpui_kit::div()
            .w_full()
            .flex()
            .justify_center()
            .py_3()
            .text_xs()
            .opacity(0.6)
            .child(label.clone())
            .into_any_element(),

        Item::Notice(text) => gpui_kit::div()
            .w_full()
            .flex()
            .justify_center()
            .px_8()
            .py_1()
            .text_xs()
            .text_center()
            .opacity(0.6)
            .child(text.clone())
            .into_any_element(),

        Item::Bubble { sender, who, body, time, you, edited, starts_run } => {
            let hl = search.hl(index);
            let bubble = match body {
                Body::Text(text) => {
                    let b = text_bubble(rich_text(("message-text", index), text, hl.as_ref()));
                    if *you { b } else { b.with_variant(BubbleVariant::Secondary) }
                }
                Body::Muted(text) => text_bubble(text.clone()).with_variant(BubbleVariant::Muted),
                Body::Attachment(att) => attachment_bubble(index, att, who, time, hl.as_ref(), media, window, cx),
            };

            // The time sits beside the bubble, on the outer side of the row
            // (left of own messages, right of others'), so it costs no height.
            let stamp = if *edited { format!("Edited {time}") } else { time.clone() };
            let time_label = gpui_kit::div()
                .flex_none()
                .whitespace_nowrap()
                .pb_1()
                .text_xs()
                .opacity(0.5)
                .child(stamp);

            let row = gpui_kit::div().w_full().min_w_0().flex().items_end().gap_2();
            let row = if *you {
                row.justify_end().child(time_label).child(bubble)
            } else {
                row.justify_start().child(bubble).child(time_label)
            };

            let mut message = Message::new()
                .with_stack_style(StyleRefinement::default().gap_0p5())
                .alignment(if *you { MessageAlignment::End } else { MessageAlignment::Start })
                .content(MessageContent::new().child(row));

            if let Some(name) = sender {
                message = message.header(MessageHeader::new().child(name.clone()));
            }

            // Tight spacing inside a run, a bit more between runs.
            gpui_kit::div()
                .w_full()
                .pt(px(if *starts_run { 8. } else { 0. }))
                .child(message)
                .into_any_element()
        }
    }
}

// ------------------------------------------------------------------ app ----

enum Screen {
    /// File picker / drop zone, with the last error (if any).
    Picker { error: Option<SharedString> },
    /// Asks which of the senders is the person looking at the chat.
    Who {
        export: Rc<export::Export>,
        /// Sender and number of messages, most active first.
        senders: Vec<(String, usize)>,
    },
    Chat {
        /// Kept to be able to pick another person.
        export: Rc<export::Export>,
        title: SharedString,
        items: Rc<Vec<Item>>,
        /// Folded text of each row, for searching.
        haystacks: Rc<Vec<Option<Vec<char>>>>,
        /// First row of every day, for "jump to date".
        days: Rc<Vec<DayRow>>,
        media: Rc<Media>,
        scroller: Entity<MessageScrollerState>,
        _observe_scroller: Subscription,
    },
}

struct SearchState {
    input: Entity<InputState>,
    /// The search bar replaces the header.
    open: bool,
    needle: Vec<char>,
    /// Rows that contain the needle, oldest first.
    matches: Vec<usize>,
    /// Which of `matches` the search is on.
    current: Option<usize>,
    /// Date picker behind the calendar button.
    calendar: Entity<CalendarState>,
    date_open: bool,
    _subscription: Subscription,
    _calendar_subscription: Subscription,
}

struct Wev {
    focus: FocusHandle,
    search: SearchState,
    /// Scrub bar of the sticky player below the header.
    bar_slider: Entity<SliderState>,
    _bar_subscription: Subscription,
    screen: Screen,
    /// Explicit "who am I" override (`WEV_ME` / CLI); otherwise guessed.
    me_override: Option<String>,
}

/// Name shown in the header: the other person in a 1:1 chat, otherwise the
/// chat/group name from the file name, otherwise the participants.
fn chat_name(export: &export::Export, me: &str) -> String {
    let mut others: Vec<&str> = Vec::new();
    for s in export.messages.iter().filter_map(|m| m.sender.as_deref()) {
        if s != me && !others.contains(&s) {
            others.push(s);
        }
    }
    match (others.as_slice(), export.title.as_deref()) {
        ([one], _) => one.to_string(),
        (_, Some(title)) => title.to_string(),
        ([], None) => "Chat".to_string(),
        (many, None) => {
            let shown = many.iter().take(3).copied().collect::<Vec<_>>().join(", ");
            if many.len() > 3 { format!("{shown}, …") } else { shown }
        }
    }
}

impl Wev {
    fn new(me_override: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // `init` forces the light theme; follow the OS from here on.
        Theme::sync_system_appearance(Some(window), cx);
        cx.observe_window_appearance(window, |_, window, cx| {
            Theme::sync_system_appearance(Some(window), cx);
        })
        .detach();

        // Refresh the voice-note rows while something plays or is being decoded.
        cx.spawn(async move |this, cx| {
            let mut was_active = false;
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                let active = audio::is_playing() || audio::is_loading();
                if (active || was_active) && this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
                was_active = active;
            }
        })
        .detach();

        let bar_slider = cx.new(|_| SliderState::new().min(0.).max(1.).step(0.001));
        let bar_subscription = cx.subscribe(&bar_slider, |_, _, event: &SliderEvent, _| {
            if let SliderEvent::Change(value) = event {
                audio::seek_current(value.end());
            }
        });

        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search…"));
        let subscription =
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => this.update_search(cx),
                // Enter goes to the next older match, Shift+Enter back to a newer one.
                InputEvent::PressEnter { shift, .. } => this.step_search(!*shift, cx),
                _ => {}
            });

        let calendar = cx.new(|cx| CalendarState::new(window, cx));
        let calendar_subscription =
            cx.subscribe(&calendar, |this, _, event: &CalendarEvent, cx| {
                let CalendarEvent::Selected(date) = event;
                this.search.date_open = false;
                let picked = date.format("%Y-%m-%d").and_then(|text| {
                    let mut parts = text.split('-').map(|p| p.parse::<u32>().ok());
                    Some((parts.next()??, parts.next()??, parts.next()??))
                });
                if let Some((y, m, d)) = picked {
                    this.jump_to_date((y, m, d), cx);
                }
                cx.notify();
            });

        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        Wev {
            focus,
            search: SearchState {
                input,
                open: false,
                needle: Vec::new(),
                matches: Vec::new(),
                current: None,
                calendar,
                date_open: false,
                _subscription: subscription,
                _calendar_subscription: calendar_subscription,
            },
            bar_slider,
            _bar_subscription: bar_subscription,
            screen: Screen::Picker { error: None },
            me_override,
        }
    }

    /// Loads an export and switches to the chat view; on failure goes back to
    /// the picker with an error message.
    fn open(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        match export::load(path) {
            Ok(export) => {
                // Audio of the previous chat must not keep playing.
                audio::stop();
                self.close_search(window, cx);
                let export = Rc::new(export);
                match self.me_override.clone() {
                    Some(me) => self.show_chat(export, me, window, cx),
                    None => self.choose_person(export, false, window, cx),
                }
            }
            Err(e) => {
                self.screen = Screen::Picker { error: Some(e.into()) };
            }
        }
        cx.notify();
    }

    /// Ask who "you" are in the chat: your messages go on the right. Nothing
    /// to ask with a single sender, or (unless `force`) in a chat between two
    /// people, where the file is named after the other one.
    fn choose_person(&mut self, export: Rc<export::Export>, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut senders: Vec<(String, usize)> = Vec::new();
        // Only people who wrote something: in a group, notices such as
        // "X added Y" carry the group's name as sender.
        let written = export
            .messages
            .iter()
            .filter(|m| !matches!(m.content, Content::System(_)))
            .filter_map(|m| m.sender.as_deref());
        for name in written {
            match senders.iter_mut().find(|(n, _)| n == name) {
                Some((_, count)) => *count += 1,
                None => senders.push((name.to_string(), 1)),
            }
        }
        if senders.len() < 2 {
            let me = senders.pop().map(|(n, _)| n).unwrap_or_default();
            self.show_chat(export, me, window, cx);
            return;
        }
        if let (false, [(a, _), (b, _)], Some(title)) = (force, senders.as_slice(), export.title.as_deref()) {
            let me = if a == title {
                Some(b)
            } else if b == title {
                Some(a)
            } else {
                None
            };
            if let Some(me) = me.cloned() {
                self.show_chat(export, me, window, cx);
                return;
            }
        }
        senders.sort_by(|a, b| b.1.cmp(&a.1));
        window.set_window_title(&format!("{} – WhatsApp Export Viewer", chat_name(&export, "")));
        self.screen = Screen::Who { export, senders };
        cx.notify();
    }

    /// Back from the chat to the question "who are you?".
    fn change_person(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Chat { export, .. } = &self.screen else { return };
        let export = export.clone();
        audio::stop();
        self.close_search(window, cx);
        self.choose_person(export, true, window, cx);
    }

    /// Show the conversation with the messages of `me` on the right
    /// (`me` may be empty: then everybody is on the left).
    fn show_chat(&mut self, export: Rc<export::Export>, me: String, window: &mut Window, cx: &mut Context<Self>) {
        let (items, days) = build_items(&export.messages, &me);
        let haystacks: Vec<Option<Vec<char>>> =
            items.iter().map(|i| search_text(i).map(|t| search::fold_str(&t))).collect();

        let scroller = cx.new(|cx| MessageScrollerState::new(items.len(), cx));
        let observe = cx.observe(&scroller, |_, _, cx| cx.notify());

        let name = chat_name(&export, &me);
        window.set_window_title(&format!("{name} – WhatsApp Export Viewer"));

        self.screen = Screen::Chat {
            title: name.into(),
            items: Rc::new(items),
            haystacks: Rc::new(haystacks),
            days: Rc::new(days),
            media: Rc::new(Media::new(export.media.clone())),
            export,
            scroller,
            _observe_scroller: observe,
        };
        self.setup_calendar(window, cx);
        cx.notify();
    }

    /// Leave the current chat and go back to the picker / drop zone.
    fn close_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        audio::stop();
        self.close_search(window, cx);
        window.set_window_title("WhatsApp Export Viewer");
        self.screen = Screen::Picker { error: None };
        cx.notify();
    }

    /// Limit the date picker to the days of the chat and start at the last one.
    fn setup_calendar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Chat { days, .. } = &self.screen else { return };
        let date = |&((y, m, d), _): &DayRow| chrono::NaiveDate::from_ymd_opt(y as i32, m, d);
        let (Some(first), Some(last)) = (days.first().and_then(date), days.last().and_then(date))
        else {
            return;
        };
        self.search.calendar.update(cx, |calendar, cx| {
            calendar.set_disabled_matcher(Matcher::interval(Some(first), Some(last)), window, cx);
            calendar.set_date(last, window, cx);
        });
    }

    /// Scroll to the first message on `date` (or the next day that has any).
    fn jump_to_date(&mut self, date: (u32, u32, u32), cx: &mut Context<Self>) {
        let Screen::Chat { days, scroller, .. } = &self.screen else { return };
        let row = days.iter().find(|(day, _)| *day >= date).or(days.last()).map(|&(_, row)| row);
        if let Some(row) = row {
            scroller.update(cx, |s, cx| {
                s.scroll_to_item(row, cx);
            });
        }
    }

    /// Show the search bar (Ctrl/Cmd+F or the header button) and focus it.
    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.screen, Screen::Chat { .. }) {
            return;
        }
        self.search.open = true;
        self.search.input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }

    /// Hide the search bar and clear the search (highlights disappear).
    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let was_open = self.search.open;
        self.search.open = false;
        self.search.date_open = false;
        self.search.needle.clear();
        self.search.matches.clear();
        self.search.current = None;
        self.search.input.update(cx, |input, cx| input.set_value("", window, cx));
        if was_open {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    /// Re-run the search for the text in the box and jump to the newest match.
    fn update_search(&mut self, cx: &mut Context<Self>) {
        let text = self.search.input.read(cx).value();
        self.search.needle = search::needle(&text);
        self.search.matches = match &self.screen {
            Screen::Chat { haystacks, .. } => search::find_matches(haystacks, &self.search.needle),
            _ => Vec::new(),
        };
        self.search.current = self.search.matches.len().checked_sub(1);
        self.scroll_to_match(cx);
        cx.notify();
    }

    /// Move to the next older (`older`) or newer match, wrapping around.
    fn step_search(&mut self, older: bool, cx: &mut Context<Self>) {
        let n = self.search.matches.len();
        if n == 0 {
            return;
        }
        let current = self.search.current.unwrap_or(n - 1);
        self.search.current = Some(if older { (current + n - 1) % n } else { (current + 1) % n });
        self.scroll_to_match(cx);
        cx.notify();
    }

    fn scroll_to_match(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.search.current.and_then(|c| self.search.matches.get(c).copied())
        else {
            return;
        };
        if let Screen::Chat { scroller, .. } = &self.screen {
            // One row of context above the match.
            scroller.update(cx, |s, cx| {
                s.scroll_to_item(index.saturating_sub(1), cx);
            });
        }
    }

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open".into()),
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.first() {
                    this.update_in(cx, |this, window, cx| this.open(path, window, cx)).ok();
                }
            }
        })
        .detach();
    }

    /// Top bar of the chat view: chat name, search and a button to go back to
    /// the start screen. While searching it turns into the search bar.
    fn render_header(&self, title: SharedString, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().semantic_tokens().colors;

        let bar = gpui_kit::div()
            .w_full()
            .flex_none()
            .h(px(48.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(colors.border);

        if self.search.open {
            let found = self.search.matches.len();
            let status = if self.search.needle.is_empty() {
                None
            } else if found == 0 {
                Some("No results".to_string())
            } else {
                Some(format!("{} of {}", self.search.current.map_or(found, |c| c + 1), found))
            };

            return bar
                .child(
                    Button::new("search-close")
                        .icon(IconName::ArrowLeft)
                        .outline()
                        .compact()
                        .on_click(cx.listener(|this, _, window, cx| this.close_search(window, cx))),
                )
                .child(
                    gpui_kit::div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.search.input).cleanable(true)),
                )
                .children(status.map(|text| {
                    gpui_kit::div().flex_none().whitespace_nowrap().text_xs().opacity(0.7).child(text)
                }))
                .child(
                    Popover::new("search-date")
                        .anchor(Anchor::TopRight)
                        .open(self.search.date_open)
                        .on_open_change({
                            let this = cx.entity();
                            move |open, _, cx| {
                                let open = *open;
                                this.update(cx, |this, cx| {
                                    this.search.date_open = open;
                                    cx.notify();
                                });
                            }
                        })
                        .trigger(
                            Button::new("search-date-open")
                                .icon(IconName::Calendar)
                                .outline()
                                .compact(),
                        )
                        .content({
                            let calendar = self.search.calendar.clone();
                            move |_, _, _| Calendar::new(&calendar).first_day_of_week(chrono::Weekday::Mon)
                        }),
                )
                .child(
                    Button::new("search-older")
                        .icon(IconName::ChevronUp)
                        .outline()
                        .compact()
                        .disabled(found == 0)
                        .on_click(cx.listener(|this, _, _, cx| this.step_search(true, cx))),
                )
                .child(
                    Button::new("search-newer")
                        .icon(IconName::ChevronDown)
                        .outline()
                        .compact()
                        .disabled(found == 0)
                        .on_click(cx.listener(|this, _, _, cx| this.step_search(false, cx))),
                )
                .into_any_element();
        }

        bar.justify_between()
            .gap_3()
            .child(
                gpui_kit::div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                gpui_kit::div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("search-open")
                            .icon(IconName::Search)
                            .outline()
                            .compact()
                            .on_click(cx.listener(|this, _, window, cx| this.open_search(window, cx))),
                    )
                    .child(
                        Button::new("change-person")
                            .label("View as…")
                            .outline()
                            .compact()
                            .on_click(cx.listener(|this, _, window, cx| this.change_person(window, cx))),
                    )
                    .child(
                        Button::new("open-another")
                            .label("Open another…")
                            .outline()
                            .compact()
                            .on_click(cx.listener(|this, _, window, cx| this.close_chat(window, cx))),
                    ),
            )
            .into_any_element()
    }

    /// Sticky bar under the header for the audio message that is loaded:
    /// play/pause, title, scrub bar, time and a dismiss button.
    fn render_player_bar(
        &self,
        snap: audio::Snapshot,
        media: &Media,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.theme().semantic_tokens().colors;
        let title = snap.key.as_deref().map(|k| media.title(k)).unwrap_or_default();

        let fraction = if snap.duration.is_zero() {
            0.0
        } else {
            (snap.position.as_secs_f32() / snap.duration.as_secs_f32()).clamp(0.0, 1.0)
        };
        if (self.bar_slider.read(cx).value().end() - fraction).abs() > 0.002 {
            self.bar_slider.update(cx, |state, cx| state.set_value(fraction, window, cx));
        }

        gpui_kit::div()
            .w_full()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(colors.border)
            .child(
                Button::new("player-toggle")
                    .icon(if snap.playing { IconName::Pause } else { IconName::Play })
                    .outline()
                    .compact()
                    .on_click(cx.listener(|_, _, _, cx| {
                        audio::toggle_current();
                        cx.notify();
                    })),
            )
            .child(
                gpui_kit::div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        gpui_kit::div()
                            .text_xs()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(Slider::new(&self.bar_slider).horizontal()),
            )
            .child(
                gpui_kit::div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_xs()
                    .opacity(0.7)
                    .child(format!("{} / {}", clock(snap.position), clock(snap.duration))),
            )
            .child(
                Button::new("player-close")
                    .icon(IconName::Close)
                    .outline()
                    .compact()
                    .on_click(cx.listener(|_, _, _, cx| {
                        audio::stop();
                        cx.notify();
                    })),
            )
    }

    /// "Who are you in this chat?": one button per sender.
    fn render_who(
        &self,
        export: &Rc<export::Export>,
        senders: &[(String, usize)],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().semantic_tokens().colors;

        let people = senders.iter().enumerate().map(|(i, (name, count))| {
            let name = name.clone();
            Button::new(("who", i))
                .label(format!("{name} · {count}"))
                .outline()
                .on_click(cx.listener(move |this, _, window, cx| {
                    let Screen::Who { export, .. } = &this.screen else { return };
                    let export = export.clone();
                    this.show_chat(export, name.clone(), window, cx);
                }))
        });

        gpui_kit::div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                gpui_kit::div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .w(px(420.))
                    .max_h_full()
                    .min_h_0()
                    .child(gpui_kit::div().text_lg().font_weight(FontWeight::SEMIBOLD).child("Who are you in this chat?"))
                    .child(
                        gpui_kit::div()
                            .text_sm()
                            .text_color(colors.muted_foreground)
                            .child(format!(
                                "{}. Your messages are shown on the right.",
                                chat_name(export, "")
                            )),
                    )
                    .child(
                        gpui_kit::div()
                            .id("who-list")
                            .flex()
                            .flex_col()
                            .gap_2()
                            .min_h_0()
                            .overflow_y_scroll()
                            .children(people),
                    )
                    .child(
                        gpui_kit::div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Button::new("who-nobody")
                                    .label("None of them")
                                    .compact()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let Screen::Who { export, .. } = &this.screen else { return };
                                        let export = export.clone();
                                        this.show_chat(export, String::new(), window, cx);
                                    })),
                            )
                            .child(
                                Button::new("who-back")
                                    .label("Open another…")
                                    .compact()
                                    .on_click(cx.listener(|this, _, window, cx| this.close_chat(window, cx))),
                            ),
                    ),
            )
    }

    fn render_picker(&self, error: Option<SharedString>, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().semantic_tokens().colors;

        gpui_kit::div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                gpui_kit::div()
                    .id("dropzone")
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .px_10()
                    .py_12()
                    .max_w(px(420.))
                    .rounded_xl()
                    .border_2()
                    .border_dashed()
                    .border_color(colors.border)
                    .drag_over::<ExternalPaths>(move |style, _, _, _| {
                        style.border_color(colors.primary).bg(colors.primary.opacity(0.08))
                    })
                    .child(gpui_kit::div().text_lg().font_weight(FontWeight::SEMIBOLD).child("Open a WhatsApp export"))
                    .child(
                        gpui_kit::div()
                            .text_sm()
                            .text_center()
                            .text_color(colors.muted_foreground)
                            .child("Drop the exported .zip (or _chat.txt) here"),
                    )
                    .child(
                        Button::new("choose-file")
                            .label("Choose file…")
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_file(window, cx);
                            })),
                    )
                    .children(error.map(|e| {
                        gpui_kit::div()
                            .text_sm()
                            .text_center()
                            .text_color(colors.destructive)
                            .child(e)
                    })),
            )
    }
}

impl Render for Wev {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.screen {
            Screen::Picker { error } => self.render_picker(error.clone(), cx).into_any_element(),
            Screen::Who { export, senders } => self.render_who(export, senders, cx).into_any_element(),
            Screen::Chat { title, items, media, scroller, .. } => {
                let items = items.clone();
                let media = media.clone();
                let media_for_bar = media.clone();
                let view = SearchView {
                    needle: self.search.needle.clone(),
                    current_item: self
                        .search
                        .current
                        .and_then(|c| self.search.matches.get(c).copied()),
                };
                let list = MessageScroller::new("conversation", scroller.clone(), move |index, window, cx| {
                    match items.get(index) {
                        Some(item) => render_item(index, item, &media, &view, window, cx),
                        None => gpui_kit::div().into_any_element(),
                    }
                })
                // The scroller's default row gap is 2rem; WhatsApp packs bubbles tight.
                .with_row_style(StyleRefinement::default().pt(px(1.)).pb(px(1.)))
                .w_full();

                // Sticky player while an audio message is loaded and not finished.
                let player = audio::snapshot().filter(|s| s.key.is_some() && !s.finished());
                let header = self.render_header(title.clone(), cx);
                let player = player.map(|snap| self.render_player_bar(snap, &media_for_bar, window, cx));

                gpui_kit::div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(header)
                    .children(player)
                    .child(gpui_kit::div().flex_1().min_h_0().child(list))
                    .into_any_element()
            }
        };

        // Dropping a file anywhere in the window opens it (also while viewing a chat).
        gpui_kit::div()
            .size_full()
            .key_context("Wev")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &OpenSearch, window, cx| this.open_search(window, cx)))
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                if this.search.open {
                    this.close_search(window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(path) = paths.paths().first() {
                    this.open(path, window, cx);
                }
            }))
            .child(body)
    }
}

/// macOS shows the icon of the app bundle; when started with `cargo run`
/// there is none, so set the Dock icon explicitly.
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else { return };
    let data = NSData::with_bytes(include_bytes!("../assets/icon-512.png"));
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else { return };
    #[allow(unused_unsafe)]
    unsafe {
        NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
    }
}

/// Window icon for X11; Windows and macOS take theirs from the executable /
/// app bundle, and Wayland from the `.desktop` file (`assets/wev.desktop`).
#[cfg(all(unix, not(target_os = "macos")))]
fn window_icon() -> Option<Arc<image::RgbaImage>> {
    let png = include_bytes!("../assets/icon-256.png");
    let icon = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    Some(Arc::new(icon.to_rgba8()))
}

/// Usage: `wev [EXPORT.zip|chat.txt] [YOUR_NAME]`
///
/// Without arguments the file picker / drop zone is shown. `YOUR_NAME` (or
/// `$WEV_ME`) overrides the guess of which sender is you.
fn main() {
    let mut args = env::args().skip(1);
    let path = args.next();
    let me = args.next().or_else(|| env::var("WEV_ME").ok());

    // Closing the window ends the program on every platform (on macOS the
    // default would keep it running without a window).
    application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .with_assets(assets::Assets)
        .run(move |cx| {
        init(cx);

        // Leave nothing behind: remove the files extracted to open attachments.
        media::cleanup_stale_temp();
        cx.on_app_quit(|_| async { media::cleanup_temp() }).detach();

        #[cfg(target_os = "macos")]
        set_dock_icon();

        // Cmd+Q on macOS.
        cx.on_action(|_: &QuitApp, cx| cx.quit());
        if cfg!(target_os = "macos") {
            cx.bind_keys([KeyBinding::new("cmd-q", QuitApp, None)]);
        }

        // Ctrl+F (Cmd+F on macOS) opens the search; Escape closes it.
        let find = if cfg!(target_os = "macos") { "cmd-f" } else { "ctrl-f" };
        cx.bind_keys([
            KeyBinding::new(find, OpenSearch, Some("Wev")),
            KeyBinding::new("escape", Escape, Some("Wev")),
        ]);

        #[allow(unused_mut)]
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(480.), px(820.)),
                cx,
            ))),
            window_min_size: Some(size(px(320.), px(400.))),
            app_id: Some("wev".into()),
            ..WindowOptions::default()
        };

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            options.icon = window_icon();
        }

        open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                let mut app = Wev::new(me, window, cx);
                if let Some(path) = path {
                    app.open(Path::new(&path), window, cx);
                }
                app
            })
        })
        .expect("Failed to open window");

        // Bring the app (and its new window) in front of other apps.
        cx.activate(true);
    });
}
