//! Administrator edits are approved against a server-held preview, never the current contents of the form.
use std::rc::Rc;

use serde_json::{json, Value};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedPixelBuffer, VecModel};

use crate::{feature_context::Context, EditorCover, EditorRow, MusicEditor, StudioWindow};

const INVALID: &str = "Хаб вернул неполные данные редактора. Обновите список.";

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { ctx: ctx.clone(), window: window.as_weak() });
    let panel = window.global::<MusicEditor>();
    let weak = Rc::downgrade(&state);
    panel.on_search(move |mode| {
        if let Some(state) = weak.upgrade() { state.search(mode); }
    });
    let weak = window.as_weak();
    panel.on_select(move |index, checked| {
        let Some(window) = weak.upgrade() else { return };
        let panel = window.global::<MusicEditor>();
        if panel.get_busy() { return; }
        let rows = panel.get_rows();
        for (i, mut row) in rows.iter().enumerate() {
            if (index == -1 || index == i as i32) && checked != row.selected {
                row.selected = checked;
                rows.set_row_data(i, row);
            }
        }
        selection(&panel);
    });
    let weak = Rc::downgrade(&state);
    panel.on_find_art(move || {
        let Some(state) = weak.upgrade() else { return };
        let Some(window) = state.window.upgrade() else { return };
        let panel = window.global::<MusicEditor>();
        let query = panel.get_cover_query().trim().to_owned();
        if query.is_empty() || query.chars().count() > 512 {
            panel.set_message("Введите запрос от 1 до 512 символов.".into());
            return;
        }
        state.send("covers", Some(json!({"query":query})), |panel, response| {
            let offers = response["covers"].as_array().ok_or(INVALID)?.iter().map(art).collect::<Option<Vec<_>>>().ok_or(INVALID)?;
            panel.set_cover(Default::default());
            panel.set_message(if offers.is_empty() { "Подходящих обложек нет. Попробуйте другой запрос." }
                              else { "Выберите обложку. Размер указан для записи в файл." }.into());
            panel.set_offers(ModelRc::new(VecModel::from(offers)));
            Ok(())
        });
    });
    let weak = window.as_weak();
    panel.on_pick_art(move |i| {
        let Some(window) = weak.upgrade() else { return };
        let panel = window.global::<MusicEditor>();
        if panel.get_busy() { return; }
        let choice = usize::try_from(i).ok().and_then(|index| panel.get_offers().row_data(index));
        panel.set_cover(choice.unwrap_or_default());
        panel.set_screen(0);
        panel.set_message(Default::default());
    });
    let weak = Rc::downgrade(&state);
    panel.on_preview(move |undo| {
        if let Some(state) = weak.upgrade() { state.preview(undo); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_confirm(move || {
        if let Some(state) = weak.upgrade() { state.confirm(); }
    });
    state
}

fn selection(panel: &MusicEditor<'_>) {
    let rows = panel.get_rows();
    let mut selected = rows.iter().filter(|row| row.selected);
    let first = selected.next();
    panel.set_count(if first.is_some() { 1 + selected.count() as i32 } else { 0 });
    panel.set_cover_query(first.map(|row| row.album_query).unwrap_or_default());
    panel.set_cover(Default::default());
    panel.set_offers(ModelRc::default());
    panel.set_song_title(Default::default());
    panel.set_correction(false);
}

fn token(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn art(row: &Value) -> Option<EditorCover> {
    let key = row["key"].as_str().filter(|s| token(s))?;
    let data = row["thumbnail"].as_str()?;
    if data.len() != 96 * 96 * 3 * 2 || !data.is_ascii() { return None; }
    let mut buffer = SharedPixelBuffer::<slint::Rgb8Pixel>::new(96, 96);
    for (i, pixel) in buffer.make_mut_slice().iter_mut().enumerate() {
        let rgb = u32::from_str_radix(&data[i * 6..i * 6 + 6], 16).ok()?;
        *pixel = slint::Rgb8Pixel::new((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8);
    }
    Some(EditorCover { key: key.into(), label: row["label"].as_str()?.into(), thumbnail: Image::from_rgb8(buffer) })
}

fn item(row: &Value, selected: bool) -> Option<EditorRow> {
    let title = row["title"].as_str()?;
    let artist = row["artist"].as_str()?;
    let album = row["album"].as_str().unwrap_or_default();
    let mut details = vec![album.to_owned()];
    if let Some(year) = row["year"].as_i64() { details.push(year.to_string()); }
    if let Some(genre) = row["genre"].as_str() { details.push(genre.to_owned()); }
    if let Some(seconds) = row["seconds"].as_u64() { details.push(crate::queue::total_clock(seconds)); }
    details.retain(|s| !s.is_empty());
    Some(EditorRow {
        track_id: row["id"].as_u64()?.to_string().into(),
        album_id: row["album_id"].as_u64().map(|id| id.to_string()).unwrap_or_default().into(),
        label: format!("{artist} — {title}").into(), detail: details.join(" · ").into(),
        album_query: format!("{artist} {album}").trim().into(), selected,
    })
}

fn year(input: &str) -> Result<Option<u16>, &'static str> {
    let s = input.trim();
    if s.is_empty() { return Ok(None); }
    s.parse::<u16>().ok().filter(|n| s.len() == 4 && (1000..=9999).contains(n)).map(Some)
        .ok_or("Введите год четырьмя цифрами или оставьте поле пустым.")
}

fn request(panel: &MusicEditor<'_>) -> Result<Value, &'static str> {
    let ids: Vec<_> = panel.get_rows().iter().filter(|r| r.selected)
        .map(|r| r.track_id.parse::<u64>()).collect::<Result<_, _>>().map_err(|_| INVALID)?;
    if ids.is_empty() { return Err("Выберите хотя бы одну песню."); }
    let raw = panel.get_aliases();
    let aliases: Vec<_> = raw.split(';').map(str::trim).filter(|s| !s.is_empty()).collect();
    if !aliases.is_empty() && panel.get_artist().trim().is_empty() {
        return Err("Чтобы объединить варианты, укажите новое имя исполнителя.");
    }
    if aliases.len() > 20 || aliases.iter().any(|s| s.chars().count() > 512) { return Err("Укажите до 20 вариантов имени."); }
    let mut body = json!({"ids":ids, "aliases":aliases, "year":year(&panel.get_year())?, "correction":panel.get_correction()});
    for (key, value) in [("artist", panel.get_artist()), ("album", panel.get_album()), ("genre", panel.get_genre()),
                         ("title", panel.get_song_title()), ("cover", panel.get_cover().key)] {
        let value = value.trim();
        if value.chars().count() > if key == "genre" { 128 } else { 512 } { return Err("Сократите слишком длинное значение."); }
        if !value.is_empty() { body[key] = json!(value); }
    }
    if panel.get_correction() && body["title"].is_null() && body["artist"].is_null() {
        return Err("Для исправления песни укажите название или исполнителя.");
    }
    Ok(body)
}

impl State {
    fn send(&self, endpoint: &'static str, body: Option<Value>,
            receive: impl FnOnce(&MusicEditor<'_>, Value) -> Result<(), &'static str> + Send + 'static) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicEditor>();
        if panel.get_busy() { return; }
        panel.set_busy(true);
        let weak = self.window.clone();
        let client = self.ctx.hub.hub.clone();
        std::thread::spawn(move || {
            let method = if body.is_some() { "POST" } else { "GET" };
            let result = client.send(method, &format!("/api/editor/{endpoint}"), body);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let panel = window.global::<MusicEditor>();
                panel.set_busy(false);
                if let Err(error) = result.and_then(|reply| receive(&panel, reply).map_err(str::to_owned)) {
                    panel.set_message(error.into());
                }
            });
        });
    }

    fn search(&self, mode: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicEditor>();
        let mut body = json!({});
        let mut offset = 0;
        if mode == -2 {
            let queue = self.ctx.queue.borrow();
            let id = queue.current().map(|song| if song.id.is_empty() { song.listen_ref.strip_prefix("nd:").unwrap_or("") }
                                                       else { song.id.as_str() }).unwrap_or("");
            if id.is_empty() {
                panel.set_message("Текущий трек не связан с библиотекой. Найдите песню по названию.".into());
                return;
            }
            body["song_id"] = json!(id);
        } else if mode >= 0 {
            let Some(row) = panel.get_rows().row_data(mode as usize) else { return };
            let Ok(id) = row.album_id.parse::<u64>() else { return };
            body["album_id"] = json!(id);
        } else {
            offset = match mode { -3 => (panel.get_offset() - 100).max(0), -4 => panel.get_offset() + 100, _ => 0 };
            body = json!({"query":panel.get_query().trim(), "offset":offset});
        }
        self.send("search", Some(body), move |panel, response| {
            let more = response["more"].as_bool().ok_or(INVALID)?;
            let all = mode >= 0 || mode == -2;
            let rows = response["rows"].as_array().ok_or(INVALID)?.iter().map(|r| item(r, all && !more))
                .collect::<Option<Vec<_>>>().ok_or(INVALID)?;
            let message = if rows.is_empty() { "Записей Хаба нет. Измените запрос.".to_owned() }
                else if all && more { "В альбоме больше 100 песен. Выберите отдельные записи для изменения меток.".to_owned() }
                else { format!("Песни {}–{}. Проверьте выбор перед записью.", offset + 1, offset as usize + rows.len()) };
            panel.set_message(message.into());
            panel.set_rows(ModelRc::new(VecModel::from(rows)));
            panel.set_more(!all && more);
            panel.set_offset(offset);
            selection(panel);
            Ok(())
        });
    }

    fn preview(&self, undo: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicEditor>();
        let body = if undo { None } else {
            match request(&panel) {
                Ok(value) => Some(value),
                Err(message) => { panel.set_message(message.into()); return; }
            }
        };
        self.send(if undo { "undo" } else { "preview" }, body, move |panel, response| {
            let key = response["token"].as_str().filter(|s| token(s)).ok_or(INVALID)?;
            let rows = response["rows"].as_array().filter(|v| !v.is_empty()).ok_or(INVALID)?.iter()
                .map(|r| Some(EditorRow { label: r["label"].as_str()?.into(), detail: r["detail"].as_str()?.into(), ..Default::default() }))
                .collect::<Option<Vec<_>>>().ok_or(INVALID)?;
            panel.set_changes(ModelRc::new(VecModel::from(rows)));
            panel.set_token(key.into());
            panel.set_undo(undo);
            panel.set_screen(2);
            panel.set_message(if undo { "Ниже — изменения, которые будут отменены." } else { "Слева — прежние значения, справа — новые." }.into());
            Ok(())
        });
    }

    fn confirm(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicEditor>();
        if panel.get_screen() != 2 || !token(&panel.get_token()) { return; }
        let undo = panel.get_undo();
        let body = json!({"token":panel.get_token().as_str(), "confirm":if undo { "undo" } else { "apply" }});
        self.send("confirm", Some(body), move |panel, reply| {
            let count = reply["count"].as_u64().filter(|n| *n > 0 && reply["ok"] == true).ok_or(INVALID)?;
            panel.set_message(format!("{}: {count}. Обновление библиотеки поставлено в очередь.",
                                      if undo { "Восстановлено песен" } else { "Изменено песен" }).into());
            panel.set_token(Default::default());
            panel.set_rows(ModelRc::default());
            panel.set_changes(ModelRc::default());
            panel.set_more(false);
            panel.set_offset(0);
            selection(panel);
            panel.set_artist(Default::default());
            panel.set_aliases(Default::default());
            panel.set_album(Default::default());
            panel.set_genre(Default::default());
            panel.set_year(Default::default());
            panel.set_screen(0);
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_year_never_becomes_silent_bulk_noop() {
        assert_eq!(year(" 1995 "), Ok(Some(1995)));
        assert_eq!(year(""), Ok(None));
        for value in ["999", "12345", "19a5", "0000"] { assert!(year(value).is_err()); }
    }

    #[test]
    fn use_exact_hub_id_for_same_titled_recordings() {
        let row = json!({"id": 8_000_000_000_u64, "album_id":33, "artist":"Дуэт", "title":"Жизнь"});
        let song = item(&row, true).unwrap();
        assert_eq!(song.track_id.as_str(), "8000000000");
        assert_eq!(song.album_id.as_str(), "33");
        assert!(item(&json!({"title":"Жизнь", "artist":"Дуэт"}), true).is_none());
    }
}
