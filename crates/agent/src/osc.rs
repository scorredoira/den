//! Finds the OSC sequences in a pty's output, across arbitrary read
//! boundaries, for what the emulator doesn't keep.

pub struct OscScan {
    state: u8,
    osc: Vec<u8>,
}

impl OscScan {
    pub fn new() -> Self {
        Self { state: 0, osc: Vec::new() }
    }

    /// Calls `found` with each complete OSC's body (`7;file://…`), ended by
    /// BEL or ST.
    pub fn advance(&mut self, bytes: &[u8], mut found: impl FnMut(&[u8])) {
        for &byte in bytes {
            match (self.state, byte) {
                (0, 0x1b) => self.state = 1,
                (1, b']') => { self.osc.clear(); self.state = 2; }
                (1, _) => self.state = 0,
                (2, 7) | (3, b'\\') => { found(&self.osc); self.state = 0; }
                (2, 0x1b) => self.state = 3,
                (2, _) if self.osc.len() < 8192 => self.osc.push(byte),
                (2 | 3, _) => { self.osc.clear(); self.state = 0; }
                _ => {}
            }
        }
    }
}
