use std::collections::VecDeque;

/// Bounded PCM buffer. The oldest audio is discarded on overflow.
pub(super) struct Ring {
    data: VecDeque<u8>,
    capacity: usize,
    dropped: usize,
    underruns: usize,
}

impl Ring {
    pub(super) fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            data: VecDeque::with_capacity(capacity),
            capacity,
            dropped: 0,
            underruns: 0,
        }
    }

    pub(super) fn write(&mut self, data: &[u8]) {
        let skip = data.len().saturating_sub(self.capacity);
        let data = &data[skip..];
        let discard = (self.data.len() + data.len()).saturating_sub(self.capacity);
        self.data.drain(..discard);
        self.dropped += skip + discard;
        self.data.extend(data);
    }

    pub(super) fn read_silence(&mut self, dest: &mut [u8]) -> usize {
        let read = dest.len().min(self.data.len());
        for (byte, value) in dest.iter_mut().zip(self.data.drain(..read)) {
            *byte = value;
        }
        dest[read..].fill(0);
        self.underruns += dest.len() - read;
        read
    }

    pub(super) fn stats(&self) -> (usize, usize, usize) {
        (self.data.len(), self.dropped, self.underruns)
    }

    pub(super) fn reset(&mut self) {
        self.data.clear();
    }
}
