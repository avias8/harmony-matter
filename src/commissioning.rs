//! The bridge's Matter setup passcode and discriminator.
//!
//! Generated once, kept in the state directory, never the well-known test values.
//! The passcode is a secret: it is shown only by `pairing-code` and on a first start.

use std::fmt;
use std::io;
use std::path::Path;

use rand::RngExt;

use rs_matter::pairing::qr::{
    CommFlowType, NoOptionalData, Qr, QrPayload, QrTextType, no_optional_data,
};
use rs_matter::pairing::{
    BasicCommData, DiscoveryCapabilities, Spake2pVerifierPassword, Spake2pVerifierPasswordRef,
};

const FILE_NAME: &str = "commissioning";

/// The discriminator of the Matter test devices; avoided so that the bridge is not mistaken
/// for one.
const TEST_DISCRIMINATOR: u16 = 3840;

#[derive(Clone, PartialEq)]
pub struct Commissioning {
    passcode: u32,
    discriminator: u16,
}

impl fmt::Debug for Commissioning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Commissioning(<hidden>)")
    }
}

/// Matter Core spec 5.1.7.1: 1 to 99999998 without the trivial values.
fn is_valid_passcode(passcode: u32) -> bool {
    const INVALID: [u32; 12] = [
        0, 11111111, 22222222, 33333333, 44444444, 55555555, 66666666, 77777777, 88888888,
        99999999, 12345678, 87654321,
    ];
    passcode <= 99_999_998 && !INVALID.contains(&passcode) && passcode != 20202021
}

impl Commissioning {
    fn generate() -> Self {
        let mut rng = rand::rng();
        let passcode = loop {
            let candidate = rng.random_range(1..=99_999_998u32);
            if is_valid_passcode(candidate) {
                break candidate;
            }
        };
        let discriminator = loop {
            let candidate = rng.random_range(0..4096u16);
            if candidate != TEST_DISCRIMINATOR {
                break candidate;
            }
        };
        Self {
            passcode,
            discriminator,
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let mut passcode = None;
        let mut discriminator = None;
        for line in text.lines() {
            match line.trim().split_once('=') {
                Some(("passcode", v)) => passcode = v.trim().parse::<u32>().ok(),
                Some(("discriminator", v)) => discriminator = v.trim().parse::<u16>().ok(),
                _ => {}
            }
        }
        let this = Self {
            passcode: passcode?,
            discriminator: discriminator?,
        };
        (is_valid_passcode(this.passcode) && this.discriminator < 4096).then_some(this)
    }

    fn to_text(&self) -> String {
        format!(
            "passcode={:08}\ndiscriminator={}\n",
            self.passcode, self.discriminator
        )
    }

    /// Reads the values from the state directory, or generates and stores them on first use.
    /// The flag says whether they were just generated.
    pub fn load_or_create(state_dir: &Path) -> io::Result<(Self, bool)> {
        let path = state_dir.join(FILE_NAME);
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).map(|c| (c, false)).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is damaged; delete the state directory to start over",
                        path.display()
                    ),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let this = Self::generate();
                std::fs::create_dir_all(state_dir)?;
                std::fs::write(&path, this.to_text())?;
                Ok((this, true))
            }
            Err(e) => Err(e),
        }
    }

    pub fn comm_data(&self) -> BasicCommData {
        BasicCommData {
            password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
                &self.passcode.to_le_bytes(),
            )),
            discriminator: self.discriminator,
        }
    }

    /// The text a QR code carries (`MT:...`) and the 11-digit manual pairing code.
    pub fn pairing_texts(
        &self,
        vid: u16,
        pid: u16,
    ) -> Result<(String, String), rs_matter::error::Error> {
        let comm_data = self.comm_data();
        let manual = comm_data.compute_pretty_pairing_code().to_string();
        let payload: QrPayload<'_, NoOptionalData> = QrPayload::new(
            DiscoveryCapabilities::IP,
            CommFlowType::Standard,
            comm_data,
            vid,
            pid,
            "",
            no_optional_data as _,
        );
        let mut buf = [0u8; 256];
        let (text, _) = payload.as_str(&mut buf)?;
        Ok((text.to_string(), manual))
    }

    /// Prints the QR code, its text and the manual pairing code to standard output.
    pub fn print_pairing_info(&self, vid: u16, pid: u16) -> Result<(), rs_matter::error::Error> {
        let (qr_text, manual) = self.pairing_texts(vid, pid)?;
        let mut tmp = vec![0u8; 4096];
        let mut out = vec![0u8; 4096];
        let qr = Qr::compute(&qr_text, &mut tmp, &mut out)?;
        const BORDER: u8 = 2;
        let mut line = vec![0u8; 1024];
        for y in qr.lines_range(QrTextType::Unicode, BORDER) {
            println!(
                "{}",
                qr.line_as_str(QrTextType::Unicode, BORDER, false, false, y, &mut line)?
                    .0
            );
        }
        println!();
        println!("Manual pairing code: {manual}");
        println!("QR code text:        {qr_text}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_trivial_and_test_passcodes() {
        for bad in [
            0,
            11111111,
            12345678,
            87654321,
            99999999,
            20202021,
            100_000_000,
        ] {
            assert!(!is_valid_passcode(bad), "{bad}");
        }
        assert!(is_valid_passcode(1));
        assert!(is_valid_passcode(99_999_998));
    }

    #[test]
    fn generated_values_are_valid_and_differ() {
        let a = Commissioning::generate();
        let b = Commissioning::generate();
        for c in [&a, &b] {
            assert!(is_valid_passcode(c.passcode));
            assert!(c.discriminator < 4096 && c.discriminator != TEST_DISCRIMINATOR);
        }
        assert!(a != b, "two generated sets are the same");
    }

    #[test]
    fn text_roundtrip_and_damaged_files() {
        let c = Commissioning {
            passcode: 4711,
            discriminator: 77,
        };
        assert_eq!(c.to_text(), "passcode=00004711\ndiscriminator=77\n");
        assert!(Commissioning::parse(&c.to_text()) == Some(c));
        assert!(Commissioning::parse("passcode=20202021\ndiscriminator=3840\n").is_none());
        assert!(Commissioning::parse("passcode=4711\n").is_none());
        assert!(Commissioning::parse("passcode=4711\ndiscriminator=5000\n").is_none());
    }

    #[test]
    fn stored_values_are_reused() {
        let dir = std::env::temp_dir().join(format!("harmony-matter-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (first, created) = Commissioning::load_or_create(&dir).unwrap();
        assert!(created);
        let (second, created) = Commissioning::load_or_create(&dir).unwrap();
        assert!(!created);
        assert!(first == second);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pairing_texts_match_the_matter_test_vector() {
        // The well-known test device (passcode 20202021, discriminator 3840, VID FFF1,
        // PID 8001, on-network) has the manual code 3497-011-2332.
        let c = Commissioning {
            passcode: 20202021,
            discriminator: 3840,
        };
        let (qr, manual) = c.pairing_texts(0xFFF1, 0x8001).unwrap();
        assert_eq!(manual, "3497-011-2332");
        assert!(qr.starts_with("MT:"), "{qr}");
        assert!(!format!("{c:?}").contains("20202021"));
    }
}
