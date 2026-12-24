//! The keys that are down, in playing order. The mono and legato voice modes
//! play the newest one and return to the one before when it is released.

/// One key. `note_id` is the host's CLAP note ID, negative when it has none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeldNote {
    pub channel: u8,
    pub note: u8,
    pub note_id: i32,
    pub velocity: f32,
}

impl HeldNote {
    /// Hosts that send CLAP notes identify them by ID; plain MIDI has none,
    /// so channel and key decide.
    pub fn is(&self, channel: u8, note: u8, note_id: i32) -> bool {
        if note_id >= 0 && self.note_id >= 0 {
            return self.note_id == note_id;
        }
        self.channel == channel && self.note == note
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    held: HeldNote,
    /// The key is up, but the sustain pedal keeps the note.
    pedal: bool,
}

/// Fixed capacity: it lives on the audio thread. Ten fingers and a pedal fit;
/// beyond that the oldest key is forgotten.
#[derive(Clone, Debug)]
pub struct HeldNotes {
    entries: [Entry; Self::CAPACITY],
    count: usize,
}

impl Default for HeldNotes {
    fn default() -> Self {
        let none = HeldNote { channel: 0, note: 0, note_id: -1, velocity: 0.0 };
        Self { entries: [Entry { held: none, pedal: false }; Self::CAPACITY], count: 0 }
    }
}

impl HeldNotes {
    const CAPACITY: usize = 32;

    fn retain(&mut self, keep: impl Fn(&Entry) -> bool) {
        let mut kept = 0;
        for i in 0..self.count {
            if keep(&self.entries[i]) {
                self.entries[kept] = self.entries[i];
                kept += 1;
            }
        }
        self.count = kept;
    }

    /// A key went down. Striking a key again moves it to the top.
    pub fn press(&mut self, held: HeldNote) {
        self.retain(|e| (e.held.channel, e.held.note) != (held.channel, held.note));
        if self.count == Self::CAPACITY {
            self.entries.copy_within(1.., 0);
            self.count -= 1;
        }
        self.entries[self.count] = Entry { held, pedal: false };
        self.count += 1;
    }

    /// A key went up; with the pedal down it stays in the list.
    pub fn release(&mut self, channel: u8, note: u8, note_id: i32, pedal_down: bool) {
        if pedal_down {
            for e in &mut self.entries[..self.count] {
                e.pedal |= e.held.is(channel, note, note_id);
            }
        } else {
            self.retain(|e| !e.held.is(channel, note, note_id));
        }
    }

    /// The sustain pedal went up: only the keys still down remain.
    pub fn release_pedal(&mut self) {
        self.retain(|e| !e.pedal);
    }

    pub fn clear(&mut self) {
        self.count = 0;
    }

    pub fn contains(&self, channel: u8, note: u8, note_id: i32) -> bool {
        self.entries[..self.count].iter().any(|e| e.held.is(channel, note, note_id))
    }

    pub fn newest(&self) -> Option<HeldNote> {
        self.entries[..self.count].last().map(|e| e.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(note: u8) -> HeldNote {
        HeldNote { channel: 0, note, note_id: -1, velocity: 1.0 }
    }

    fn newest(notes: &HeldNotes) -> Option<u8> {
        notes.newest().map(|n| n.note)
    }

    #[test]
    fn releasing_returns_to_the_key_before() {
        let mut notes = HeldNotes::default();
        for n in [60, 64, 67] {
            notes.press(key(n));
        }
        notes.release(0, 64, -1, false);
        assert_eq!(newest(&notes), Some(67));
        notes.release(0, 67, -1, false);
        assert_eq!(newest(&notes), Some(60));
        notes.release(0, 60, -1, false);
        assert_eq!(newest(&notes), None);
    }

    #[test]
    fn the_pedal_keeps_released_keys() {
        let mut notes = HeldNotes::default();
        notes.press(key(60));
        notes.press(key(64));
        notes.release(0, 64, -1, true);
        assert_eq!(newest(&notes), Some(64));
        notes.release_pedal();
        assert_eq!(newest(&notes), Some(60));
        assert!(!notes.contains(0, 64, -1));
    }

    #[test]
    fn note_ids_win_over_keys() {
        let mut notes = HeldNotes::default();
        notes.press(HeldNote { note_id: 7, ..key(60) });
        notes.release(0, 60, 8, false);
        assert_eq!(newest(&notes), Some(60));
        notes.release(3, 99, 7, false);
        assert_eq!(newest(&notes), None);
    }

    #[test]
    fn a_full_list_forgets_the_oldest_key() {
        let mut notes = HeldNotes::default();
        for n in 0..40 {
            notes.press(key(n));
        }
        assert_eq!(newest(&notes), Some(39));
        assert!(!notes.contains(0, 7, -1));
        assert!(notes.contains(0, 8, -1));
        // Striking a held key again does not add a second entry.
        notes.press(key(20));
        notes.release(0, 20, -1, false);
        assert!(!notes.contains(0, 20, -1));
    }
}
