use std::time::{SystemTime, UNIX_EPOCH};
use crate::connect::protocol::TrackMeta;

/// Простой легковесный генератор псевдослучайных чисел Xorshift64 (без внешних зависимостей)
#[derive(Debug)]
struct SimpleRng(u64);

impl SimpleRng {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(987654321);
        let mut seed = nanos ^ 0x517cc1b727220a95;
        if seed == 0 {
            seed = 123456789;
        }
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() % (max as u64)) as usize
        }
    }
}

/// Менеджер очереди воспроизведения треков с поддержкой режима Shuffle
#[derive(Debug)]
pub struct PlaybackQueue {
    tracks: Vec<TrackMeta>,
    order: Vec<usize>,
    current_index: usize,
    is_shuffle: bool,
    rng: SimpleRng,
    history: Vec<TrackMeta>,
}

impl Default for PlaybackQueue {
    fn default() -> Self {
        Self {
            tracks: Vec::new(),
            order: Vec::new(),
            current_index: 0,
            is_shuffle: false,
            rng: SimpleRng::new(),
            history: Vec::new(),
        }
    }
}

impl PlaybackQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Установка новой очереди и выбор начального трека
    pub fn set_queue(&mut self, tracks: Vec<TrackMeta>, start_track_id: i64) {
        if tracks.is_empty() {
            self.tracks.clear();
            self.order.clear();
            self.current_index = 0;
            return;
        }

        // Сохраняем текущий трек в историю, если он отличается от нового стартового
        if let Some(cur) = self.current().cloned() {
            if cur.id != start_track_id && self.history.last().map(|t| t.id) != Some(cur.id) {
                self.history.push(cur);
                if self.history.len() > 50 {
                    self.history.remove(0);
                }
            }
        }

        let start_pos = tracks.iter().position(|t| t.id == start_track_id).unwrap_or(0);
        let len = tracks.len();
        self.tracks = tracks;

        if self.is_shuffle {
            if start_pos > 0 {
                // Если очередь передана с предшествующими треками (историей),
                // сохраняем порядок от 0 до start_pos включительно, а перемешиваем только оставшиеся!
                let mut new_order: Vec<usize> = (0..=start_pos).collect();
                let mut remaining: Vec<usize> = ((start_pos + 1)..len).collect();
                if remaining.len() > 1 {
                    for i in (1..remaining.len()).rev() {
                        let j = self.rng.next_usize(i + 1);
                        remaining.swap(i, j);
                    }
                }
                new_order.extend(remaining);
                self.order = new_order;
                self.current_index = start_pos;
            } else {
                self.build_shuffled_order(0);
                self.current_index = 0;
            }
        } else {
            self.order = (0..len).collect();
            self.current_index = start_pos;
        }
    }

    /// Включение или отключение режима перемешивания (Shuffle)
    pub fn set_shuffle(&mut self, shuffle: bool) {
        if self.is_shuffle == shuffle {
            return;
        }

        self.is_shuffle = shuffle;
        if self.tracks.is_empty() {
            return;
        }

        let current_real_idx = self.order.get(self.current_index).copied().unwrap_or(0);

        if self.is_shuffle {
            // Перемешиваем только предстоящие треки, сохраняя историю прослушивания (0..=current_index)
            if self.current_index + 1 < self.order.len() {
                let slice = &mut self.order[(self.current_index + 1)..];
                let count = slice.len();
                if count > 1 {
                    for i in (1..count).rev() {
                        let j = self.rng.next_usize(i + 1);
                        slice.swap(i, j);
                    }
                }
            }
        } else {
            // Восстанавливаем естественный порядок треклиста
            self.order = (0..self.tracks.len()).collect();
            self.current_index = self.order.iter().position(|&idx| idx == current_real_idx).unwrap_or(0);
        }
    }

    /// Переключение режима перемешивания
    pub fn toggle_shuffle(&mut self) -> bool {
        self.set_shuffle(!self.is_shuffle);
        self.is_shuffle
    }

    /// Проверка статуса перемешивания
    #[allow(dead_code)]
    pub fn is_shuffle(&self) -> bool {
        self.is_shuffle
    }

    /// Создание случайного порядка воспроизведения (алгоритм Фишера-Йетса)
    fn build_shuffled_order(&mut self, start_real_idx: usize) {
        let len = self.tracks.len();
        if len == 0 {
            self.order.clear();
            return;
        }
        let mut remaining: Vec<usize> = (0..len).filter(|&idx| idx != start_real_idx).collect();

        // Перемешивание остальных треков
        if remaining.len() > 1 {
            for i in (1..remaining.len()).rev() {
                let j = self.rng.next_usize(i + 1);
                remaining.swap(i, j);
            }
        }

        let mut new_order = Vec::with_capacity(len);
        new_order.push(start_real_idx);
        new_order.extend(remaining);
        self.order = new_order;
    }

    /// Проверка, пуста ли очередь
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// Текущий активный трек
    pub fn current(&self) -> Option<&TrackMeta> {
        let real_idx = *self.order.get(self.current_index)?;
        self.tracks.get(real_idx)
    }

    /// Переход к следующему треку (с циклическим возвратом в начало)
    /// Переход к следующему треку с учетом флага цикличности (wrap = false останавливается в конце очереди)
    pub fn next_with_repeat(&mut self, wrap: bool) -> Option<TrackMeta> {
        if self.tracks.is_empty() {
            return None;
        }
        if self.order.len() != self.tracks.len() {
            self.order = (0..self.tracks.len()).collect();
        }
        if self.order.is_empty() {
            return None;
        }

        if self.current_index + 1 < self.order.len() {
            self.current_index += 1;
            let real_idx = self.order[self.current_index];
            self.tracks.get(real_idx).cloned()
        } else if wrap {
            self.current_index = 0;
            let real_idx = self.order[0];
            self.tracks.get(real_idx).cloned()
        } else {
            None
        }
    }

    /// Переход к следующему треку (циклически по умолчанию)
    pub fn next(&mut self) -> Option<TrackMeta> {
        self.next_with_repeat(true)
    }

    /// Переход к предыдущему треку (с сохранением истории и без случайных прыжков в конец)
    pub fn prev(&mut self) -> Option<TrackMeta> {
        if self.tracks.is_empty() {
            return None;
        }
        if self.order.len() != self.tracks.len() {
            self.order = (0..self.tracks.len()).collect();
        }

        if self.current_index > 0 {
            self.current_index -= 1;
            let real_idx = self.order[self.current_index];
            return self.tracks.get(real_idx).cloned();
        }

        // Мы находимся на самом первом треке текущего списка (current_index == 0).
        // Если у нас есть треки в истории предыдущих очередей, восстанавливаем предыдущий:
        if let Some(prev_track) = self.history.pop() {
            let prev_id = prev_track.id;
            let real_pos = if let Some(pos) = self.tracks.iter().position(|t| t.id == prev_id) {
                if let Some(ord_idx) = self.order.iter().position(|&idx| idx == pos) {
                    self.order.remove(ord_idx);
                }
                pos
            } else {
                self.tracks.insert(0, prev_track.clone());
                for idx in &mut self.order {
                    *idx += 1;
                }
                0
            };

            self.order.insert(0, real_pos);
            self.current_index = 0;
            return self.tracks.get(real_pos).cloned();
        }

        // Если истории нет:
        // В режиме Shuffle НЕ прыгаем в случайный конец очереди (order.len() - 1),
        // а остаемся на текущем первом треке (перезапуск с начала).
        if self.is_shuffle {
            self.current_index = 0;
        } else {
            // В обычном режиме циклический переход в конец
            self.current_index = self.order.len().saturating_sub(1);
        }
        let real_idx = self.order.get(self.current_index).copied().unwrap_or(0);
        self.tracks.get(real_idx).cloned()
    }

    /// Получение копии текущего списка треков
    pub fn tracks(&self) -> Vec<TrackMeta> {
        self.tracks.clone()
    }

    /// Получение списка треков в фактическом порядке воспроизведения (учитывая Shuffle)
    pub fn ordered_tracks(&self) -> Vec<TrackMeta> {
        if self.order.len() == self.tracks.len() {
            self.order
                .iter()
                .filter_map(|&idx| self.tracks.get(idx).cloned())
                .collect()
        } else {
            self.tracks.clone()
        }
    }

    /// Индекс активного трека в порядке воспроизведения
    pub fn current_order_index(&self) -> usize {
        self.current_index.min(self.order.len().saturating_sub(1))
    }

    /// Количество оставшихся треков в очереди после текущей позиции
    pub fn remaining(&self) -> usize {
        if self.order.is_empty() {
            0
        } else {
            self.order.len().saturating_sub(self.current_index + 1)
        }
    }

    /// Список ID всех треков в текущей очереди
    pub fn track_ids(&self) -> Vec<i64> {
        self.tracks.iter().map(|t| t.id).collect()
    }

    /// Добавление новых треков в конец очереди (с сохранением текущей позиции)
    pub fn append_tracks(&mut self, mut new_tracks: Vec<TrackMeta>) {
        if new_tracks.is_empty() {
            return;
        }
        let existing_ids: std::collections::HashSet<i64> = self.tracks.iter().map(|t| t.id).collect();
        new_tracks.retain(|t| !existing_ids.contains(&t.id));
        if new_tracks.is_empty() {
            return;
        }

        let old_len = self.tracks.len();
        let mut new_indices: Vec<usize> = (old_len..(old_len + new_tracks.len())).collect();
        self.tracks.append(&mut new_tracks);

        if self.is_shuffle {
            if new_indices.len() > 1 {
                for i in (1..new_indices.len()).rev() {
                    let j = self.rng.next_usize(i + 1);
                    new_indices.swap(i, j);
                }
            }
            self.order.extend(new_indices);
        } else {
            self.order.extend(new_indices);
        }
    }

    /// Обновление статуса лайка/дизлайка для трека в очереди
    pub fn update_reaction(&mut self, track_id: i64, is_liked: bool, is_disliked: bool) {
        for t in &mut self.tracks {
            if t.id == track_id {
                t.is_liked = is_liked;
                t.is_disliked = is_disliked;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_track(id: i64, title: &str) -> TrackMeta {
        TrackMeta {
            id,
            title: title.to_string(),
            artist: "Test Artist".to_string(),
            album: None,
            duration: Some(180.0),
            cover_url: None,
            is_preview: false,
            candidate_id: None,
            is_liked: false,
            is_disliked: false,
        }
    }

    #[test]
    fn test_shuffle_prev_and_next() {
        let mut queue = PlaybackQueue::new();
        queue.set_shuffle(true);

        let tracks: Vec<TrackMeta> = (1..=10).map(|i| make_test_track(i, &format!("Track {}", i))).collect();
        queue.set_queue(tracks, 1);

        assert_eq!(queue.current().unwrap().id, 1);

        // Advance 3 tracks forward
        let t2 = queue.next().expect("next track 1");
        let t3 = queue.next().expect("next track 2");
        let t4 = queue.next().expect("next track 3");

        assert_eq!(queue.current().unwrap().id, t4.id);

        // Now move backward: should return t3, t2, and track 1 in exact reverse order
        assert_eq!(queue.prev().expect("prev track 1").id, t3.id);
        assert_eq!(queue.prev().expect("prev track 2").id, t2.id);
        assert_eq!(queue.prev().expect("prev track 3").id, 1);

        // At beginning of queue in shuffle mode, prev should not wrap to the end
        assert_eq!(queue.prev().expect("prev at beginning").id, 1);

        // Can move forward again
        assert_eq!(queue.next().expect("next again").id, t2.id);
    }

    #[test]
    fn test_toggle_shuffle_preserves_past_tracks() {
        let mut queue = PlaybackQueue::new();
        let tracks: Vec<TrackMeta> = (1..=5).map(|i| make_test_track(i, &format!("Track {}", i))).collect();
        queue.set_queue(tracks, 1);

        // Natural order: 1 -> 2 -> 3
        let _ = queue.next(); // 2
        let t3 = queue.next().unwrap(); // 3
        assert_eq!(t3.id, 3);

        // Toggle shuffle ON
        queue.set_shuffle(true);
        assert_eq!(queue.current().unwrap().id, 3);

        // Prev must go to 2, then 1
        assert_eq!(queue.prev().unwrap().id, 2);
        assert_eq!(queue.prev().unwrap().id, 1);
    }

    #[test]
    fn test_history_across_queues() {
        let mut queue = PlaybackQueue::new();
        let track_a = make_test_track(100, "Old Track A");
        queue.set_queue(vec![track_a], 100);
        assert_eq!(queue.current().unwrap().id, 100);

        // New queue in shuffle mode
        queue.set_shuffle(true);
        let new_tracks = vec![
            make_test_track(200, "New Track 1"),
            make_test_track(201, "New Track 2"),
            make_test_track(202, "New Track 3"),
        ];
        queue.set_queue(new_tracks, 200);
        assert_eq!(queue.current().unwrap().id, 200);

        // Calling prev() at index 0 should retrieve Old Track A from history
        let restored = queue.prev().expect("should restore history track");
        assert_eq!(restored.id, 100);
        assert_eq!(queue.current().unwrap().id, 100);

        // Calling next() returns to Track 200
        let next = queue.next().expect("should advance back to Track 200");
        assert_eq!(next.id, 200);
    }

    #[test]
    fn test_set_queue_with_history_prefix() {
        let mut queue = PlaybackQueue::new();
        queue.set_shuffle(true);

        // A queue passed from client where tracks 1 and 2 precede track 3
        let tracks: Vec<TrackMeta> = (1..=6).map(|i| make_test_track(i, &format!("Track {}", i))).collect();
        queue.set_queue(tracks, 3); // start at track 3 (index 2)

        assert_eq!(queue.current().unwrap().id, 3);

        // Prev should return track 2, then track 1
        assert_eq!(queue.prev().unwrap().id, 2);
        assert_eq!(queue.prev().unwrap().id, 1);
    }

    #[test]
    fn test_next_with_repeat_off_stops_at_end_and_ordered_tracks() {
        let mut queue = PlaybackQueue::new();
        let tracks: Vec<TrackMeta> = (1..=3).map(|i| make_test_track(i, &format!("Track {}", i))).collect();
        queue.set_queue(tracks, 1);
        assert_eq!(queue.current_order_index(), 0);
        assert_eq!(queue.ordered_tracks().len(), 3);

        assert_eq!(queue.next_with_repeat(false).unwrap().id, 2);
        assert_eq!(queue.next_with_repeat(false).unwrap().id, 3);
        assert_eq!(queue.current_order_index(), 2);
        assert!(queue.next_with_repeat(false).is_none());
        assert_eq!(queue.next_with_repeat(true).unwrap().id, 1);
    }
}
