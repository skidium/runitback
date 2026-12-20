//! The RAM replay buffer, after gpu-screen-recorder's `replay_buffer_ram.c`:
//! encoded video is kept in memory, never written to disk until a save.
//! ffmpeg writes MPEG-TS to its stdout; the stream is cut into chunks at
//! video keyframes (forced every 2 s), and chunks older than the replay length
//! are dropped. A save is the newest PAT/PMT plus the chunks covering the
//! last N seconds, remuxed into the chosen container.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const TS: usize = 188;
/// ffmpeg's defaults (`-mpegts_start_pid`, `-mpegts_pmt_start_pid`); video is mapped first.
const VIDEO_PID: u16 = 0x100;
const PMT_PID: u16 = 0x1000;

struct Chunk {
    at: Instant,
    data: Vec<u8>,
}

pub struct TsRing {
    keep: Duration,
    chunks: VecDeque<Chunk>,
    cur: Option<Chunk>,
    pat: Option<[u8; TS]>,
    pmt: Option<[u8; TS]>,
    /// Bytes carried over between reads that didn't fill a whole packet.
    partial: Vec<u8>,
    /// Video frames fed so far (one PES each), for the capture rate.
    frames: u64,
}

impl TsRing {
    /// Keeps at least `seconds` of video (plus a keyframe interval of slack).
    pub fn new(seconds: u32) -> Self {
        Self { keep: Duration::from_secs(seconds as u64 + 3), chunks: VecDeque::new(), cur: None, pat: None, pmt: None, partial: Vec::new(), frames: 0 }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Feeds bytes as they arrive from ffmpeg's stdout.
    /// A new ffmpeg feeds the buffer from here: drop the packet the old one
    /// left half-written.
    pub fn resync(&mut self) {
        self.partial.clear();
    }

    pub fn feed(&mut self, mut bytes: &[u8], now: Instant) {
        if !self.partial.is_empty() {
            let need = TS - self.partial.len();
            let take = need.min(bytes.len());
            self.partial.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.partial.len() < TS {
                return;
            }
            let p: [u8; TS] = std::mem::take(&mut self.partial).try_into().unwrap();
            self.packet(&p, now);
        }
        while !bytes.is_empty() {
            // Resynchronise on the 0x47 sync byte if the stream ever slips.
            if bytes[0] != 0x47 {
                bytes = &bytes[1..];
                continue;
            }
            if bytes.len() < TS {
                self.partial = bytes.to_vec();
                return;
            }
            let p: &[u8; TS] = bytes[..TS].try_into().unwrap();
            self.packet(p, now);
            bytes = &bytes[TS..];
        }
    }

    fn packet(&mut self, p: &[u8; TS], now: Instant) {
        let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
        match pid {
            0 => self.pat = Some(*p),
            PMT_PID => self.pmt = Some(*p),
            _ => {
                let start = p[1] & 0x40 != 0;
                let has_adaptation = p[3] & 0x20 != 0;
                let random_access = has_adaptation && p[4] > 0 && p[5] & 0x40 != 0;
                self.frames += (pid == VIDEO_PID && start) as u64;
                if pid == VIDEO_PID && start && random_access {
                    if let Some(c) = self.cur.take() {
                        self.chunks.push_back(c);
                    }
                    self.cur = Some(Chunk { at: now, data: Vec::with_capacity(1 << 20) });
                    while self.chunks.front().is_some_and(|c| now.saturating_duration_since(c.at) > self.keep) {
                        self.chunks.pop_front();
                    }
                }
                // Before the first keyframe there's nothing decodable to keep.
                if let Some(c) = self.cur.as_mut() {
                    c.data.extend_from_slice(p);
                }
            }
        }
    }

    /// Seconds of video held, for the timer above the replay tile.
    pub fn seconds(&self, now: Instant) -> u64 {
        self.chunks.front().or(self.cur.as_ref()).map(|c| now.saturating_duration_since(c.at).as_secs()).unwrap_or(0)
    }

    pub fn bytes(&self) -> usize {
        self.chunks.iter().chain(self.cur.as_ref()).map(|c| c.data.len()).sum()
    }

    /// A playable MPEG-TS of the last `seconds` (from the keyframe at or
    /// before that point, so up to one keyframe interval more), or `None`
    /// if nothing has been captured yet.
    pub fn snapshot(&self, seconds: u32, now: Instant) -> Option<Vec<u8>> {
        let (pat, pmt) = (self.pat?, self.pmt?);
        let all: Vec<&Chunk> = self.chunks.iter().chain(self.cur.as_ref()).collect();
        let from = now.checked_sub(Duration::from_secs(seconds as u64));
        let first = match from {
            Some(from) => all.iter().rposition(|c| c.at <= from).unwrap_or(0),
            None => 0,
        };
        let mut out = Vec::with_capacity(all[first..].iter().map(|c| c.data.len()).sum::<usize>() + 2 * TS);
        out.extend_from_slice(&pat);
        out.extend_from_slice(&pmt);
        for c in &all[first..] {
            out.extend_from_slice(&c.data);
        }
        (out.len() > 2 * TS).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(pid: u16, keyframe: bool, fill: u8) -> [u8; TS] {
        let mut p = [fill; TS];
        p[0] = 0x47;
        p[1] = ((pid >> 8) as u8 & 0x1F) | if keyframe { 0x40 } else { 0 };
        p[2] = pid as u8;
        p[3] = if keyframe { 0x30 } else { 0x10 };
        if keyframe {
            p[4] = 7;
            p[5] = 0x40;
        }
        p
    }

    #[test]
    fn cuts_at_keyframes_drops_old_and_snapshots_the_tail() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut r = TsRing::new(4);
        r.feed(&pkt(0x100, false, 1), at(0)); // before any keyframe: dropped
        r.feed(&pkt(0, false, 0), at(0));
        r.feed(&pkt(0x1000, false, 0), at(0));
        for s in [0u64, 2, 4, 6, 8, 10] {
            r.feed(&pkt(0x100, true, s as u8), at(s));
            r.feed(&pkt(0x101, false, s as u8), at(s)); // audio rides along
        }
        // keep = 4 + 3 s: at 10 s the chunks from 0 and 2 are gone.
        assert_eq!(r.seconds(at(10)), 6);
        assert_eq!(r.frames(), 6, "video PES starts count; continuations and audio don't");
        let snap = r.snapshot(3, at(10)).unwrap();
        // PAT + PMT + the chunk from 6 s (≤ 7 s) onwards: 3 chunks × 2 packets.
        assert_eq!(snap.len(), (2 + 6) * TS);
        assert_eq!(snap[2 * TS + 4..2 * TS + 6], [7, 0x40]);
        assert_eq!(snap[2 * TS + 10], 6, "starts at the 6 s keyframe");
    }

    #[test]
    fn resyncs_and_joins_split_packets() {
        let t = Instant::now();
        let mut r = TsRing::new(10);
        let mut stream = vec![0u8, 1, 2]; // garbage before sync
        stream.extend_from_slice(&pkt(0, false, 0));
        stream.extend_from_slice(&pkt(0x1000, false, 0));
        stream.extend_from_slice(&pkt(0x100, true, 9));
        let (a, b) = stream.split_at(200);
        r.feed(a, t);
        r.feed(b, t);
        assert_eq!(r.bytes(), TS);
        assert!(r.snapshot(5, t).is_some());
        assert!(TsRing::new(5).snapshot(5, t).is_none());
    }
}
