//! Only the Hub's atomic claim creates banners. Browsing the release feed or
//! delivered history never claims, replays, stars or downloads an album.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{encode, strings, text, Job, RecommendationRow, State, ToolsWindow};

pub(super) struct Notices {
    next: Option<Instant>,
    pending: VecDeque<RecommendationRow>,
}

impl Default for Notices {
    fn default() -> Self { Self { next: Some(Instant::now()), pending: VecDeque::new() } }
}

impl Notices {
    fn enqueue(&mut self, claim: &Value) -> bool {
        let before = self.pending.len();
        for row in release_rows(claim, true) {
            if !self.pending.iter().any(|pending| pending.key == row.key) { self.pending.push_back(row); }
        }
        self.pending.len() != before
    }
}

fn artist_row(artist: &Value) -> Option<RecommendationRow> {
    let key = text(artist, "ref");
    let id = key.strip_prefix("dz:")?;
    if !id.parse::<u64>().is_ok_and(|n| n > 0) { return None; }
    let name = text(artist, "name").trim();
    if name.is_empty() { return None; }
    let detail = if let Some(count) = artist["nb_albums"].as_u64() {
        format!("Deezer · № {id} · альбомов: {count}")
    } else { format!("Deezer · № {id}") };
    Some(RecommendationRow { key: key.into(), title: name.into(), detail: detail.into(), flag: false })
}

fn release_rows(value: &Value, history: bool) -> impl Iterator<Item = RecommendationRow> + '_ {
    value["items"].as_array().into_iter().flatten().filter_map(move |row| {
        let key = text(row, "ref");
        if key.is_empty() { return None; }
        let seen = row["seen"].as_bool().unwrap_or(false);
        let date = text(row, "release_date");
        let detail = if history { date.into() } else {
            let count = row["track_count"].as_u64().map(|n| n.to_string()).unwrap_or_else(|| "неизвестно".into());
            format!("{date} · треков: {count} · {}", if seen { "просмотрен" } else { "новый" }).into()
        };
        Some(RecommendationRow { key: key.into(), title: format!("{} — {}", text(row, "artist"), text(row, "title")).into(), detail, flag: seen })
    })
}

impl State {
    pub(super) fn find_artist(&self, query: &str) {
        let Some(t) = self.tools.upgrade() else { return };
        if self.requests.get() != 0 { return; }
        t.set_recommendations_artist_results(ModelRc::default());
        let q = self.ctx.queue.borrow();
        let name = if query.is_empty() { q.current().map_or("", |song| song.artist.trim()) } else { query.trim() };
        if name.is_empty() { self.status("Введите имя исполнителя"); return; }
        t.set_recommendations_artist_query(name.into());
        self.request(Job::ArtistSearch { generation: self.view_generation.get() }, "GET",
            format!("/api/search?q={}", encode(name)), None);
    }

    pub(super) fn show_artist_results(&self, t: &ToolsWindow, value: &Value) {
        let subscriptions = t.get_recommendations_subscriptions();
        let rows: Vec<_> = value["artists"].as_array().into_iter().flatten().filter_map(artist_row).map(|mut row| {
            row.flag = subscriptions.iter().any(|sub| sub.key == row.key);
            row
        }).collect();
        let errors = strings(&value["errors"]).join("\n");
        self.status(if !errors.is_empty() { &errors } else if rows.is_empty() { "В каталоге Deezer не найдено исполнителей с дискографией" } else { "" });
        t.set_recommendations_artist_results(ModelRc::new(VecModel::from(rows)));
    }

    pub(super) fn show_subscriptions(&self, t: &ToolsWindow, value: &Value) {
        let rows: Vec<_> = value["items"].as_array().into_iter().flatten().filter_map(artist_row).collect();
        self.status(if rows.is_empty() { "Пока нет подписок" } else { "" });
        t.set_recommendations_subscriptions(ModelRc::new(VecModel::from(rows)));
    }

    pub(super) fn show_releases(&self, t: &ToolsWindow, value: &Value, history: bool) {
        let rows: Vec<_> = release_rows(value, history).collect();
        let errors = strings(&value["errors"]).join("\n");
        let empty = if !rows.is_empty() { "" } else if history { "Уведомлений пока нет. " } else { "Релизы не найдены. " };
        let partial = if value["partial"].as_bool().unwrap_or(false) { "Неполные данные каталога. " } else { "" };
        self.status(&format!("{partial}{empty}{errors}"));
        t.set_recommendations_releases(ModelRc::new(VecModel::from(rows)));
    }

    pub(super) fn poll_notices(&self) {
        let mut notices = self.notices.borrow_mut();
        if notices.next.is_none_or(|at| Instant::now() < at) { return; }
        let Some(ui) = self.ctx.ui.upgrade() else { return };
        if !ui.window().is_visible() || ui.window().is_minimized() || ui.get_visualizer_expanded() { return; }
        // Wait for the normal login instead of starting a second login at launch.
        if self.ctx.hub.hub.session_token().is_empty() {
            notices.next = Some(Instant::now() + Duration::from_secs(5));
            return;
        }
        notices.next = None;
        self.request(Job::Claim, "POST", "/api/releases/notifications/claim".into(), None);
    }

    pub(super) fn receive_notices(&self, result: Result<Value, String>, t: &ToolsWindow) {
        let mut notices = self.notices.borrow_mut();
        notices.next = Some(Instant::now() + Duration::from_secs(600));
        let history = t.window().is_visible() && t.get_active_panel() == 8 && t.get_recommendations_page() == 5;
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                if history { self.status(&format!("Не удалось проверить новые релизы: {error}")); }
                return;
            }
        };
        let empty = notices.pending.is_empty();
        if notices.enqueue(&value) {
            if empty { self.show_notice(&notices); }
            if history { self.refresh(); }
        } else if history && value["partial"].as_bool() == Some(true) {
            self.status(&format!("Не все подписки удалось проверить. {}", strings(&value["errors"]).join("\n")));
        }
    }

    fn show_notice(&self, notices: &Notices) {
        if let Some(ui) = self.ctx.ui.upgrade() {
            ui.set_release_notice(notices.pending.front().map(|row| row.title.clone()).unwrap_or_default());
        }
    }

    pub(super) fn dismiss_notice(&self, open: bool) {
        let mut notices = self.notices.borrow_mut();
        let Some(row) = notices.pending.pop_front() else { return };
        self.show_notice(&notices);
        drop(notices);
        if open { self.open_album(&row.key); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subscription_choices_distinguish_homonyms_and_skip_unsupported_catalogs() {
        let artists = json!([
            {"name":"Same", "ref":"dz:1"}, {"name":"Same", "ref":"dz:2"},
            {"name":"Same", "ref":"hm:1"}, {"name":"Same", "ref":"nd:1"}, {"name":"Same", "ref":"dz:0"}
        ]);
        let rows: Vec<_> = artists.as_array().unwrap().iter().filter_map(artist_row).collect();
        assert_eq!(rows.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), ["dz:1", "dz:2"]);
        assert_ne!(rows[0].detail, rows[1].detail);
    }

    #[test]
    fn a_joint_release_gets_one_banner_and_later_claims_do_not_displace_it() {
        let mut notices = Notices::default();
        let joint = json!({"items":[
            {"ref":"dz:5", "artist_ref":"dz:1", "artist":"A", "title":"Duet"},
            {"ref":"dz:5", "artist_ref":"dz:2", "artist":"B", "title":"Duet"}
        ]});
        assert!(notices.enqueue(&joint));
        assert!(!notices.enqueue(&joint));
        assert!(notices.enqueue(&json!({"items":[{"ref":"dz:6", "artist":"A", "title":"Solo"}]})));
        assert_eq!(notices.pending.pop_front().unwrap().key.as_str(), "dz:5");
        assert_eq!(notices.pending.pop_front().unwrap().key.as_str(), "dz:6");
        assert!(notices.pending.is_empty());
    }

    #[test]
    fn release_history_links_to_exact_album_not_artist_or_title() {
        let value = json!({"items":[
            {"ref":"dz:8", "artist_ref":"dz:7", "title":"Album", "artist":"Band", "release_date":"2026-03-01"},
            {"ref":"dz:9", "artist_ref":"dz:7", "title":"Album", "artist":"Band", "release_date":"2026-03-02"},
            {"artist_ref":"dz:7", "title":"Broken"}
        ]});
        let rows: Vec<_> = release_rows(&value, true).collect();
        assert_eq!(rows.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), ["dz:8", "dz:9"]);
        assert_eq!(rows[1].detail.as_str(), "2026-03-02");
    }
}
