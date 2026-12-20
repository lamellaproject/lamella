//! TLS 1.3 exporter values (RFC 8446 section 7.5), derived from the exporter
//! master secret the connection passes to its key log. Only that secret is
//! kept, once per connection, and nothing is formatted, logged or shared
//! between connections.

use alloc::boxed::Box;
use core::fmt;
use once_cell::race::OnceBox;
use rustls::{KeyLog, Tls13CipherSuite, crypto::tls13::OkmBlock};

#[derive(Default)]
pub(crate) struct Exporter(OnceBox<OkmBlock>);

impl fmt::Debug for Exporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Exporter")
    }
}

impl KeyLog for Exporter {
    fn will_log(&self, label: &str) -> bool {
        label == "EXPORTER_SECRET"
    }

    fn log(&self, label: &str, _: &[u8], secret: &[u8]) {
        if self.will_log(label) && matches!(secret.len(), 32 | 48) {
            let _ = self.0.set(Box::new(OkmBlock::new(secret)));
        }
    }
}

impl Exporter {
    pub fn derive(
        &self,
        suite: &Tls13CipherSuite,
        output: &mut [u8],
        label: &[u8],
        context: Option<&[u8]>,
    ) -> bool {
        let Some(master) = self.0.get() else {
            return false;
        };
        let hash = suite.common.hash_provider;
        let len = hash.output_len();
        if master.as_ref().len() != len
            || output.is_empty()
            || output.len() > 255 * len
            || label.is_empty()
            || label.len() > 249
        {
            return false;
        }
        // RFC 8446 sections 7.1 and 7.5. Both intermediate blocks
        // use OkmBlock, which clears its bytes on drop.
        let hkdf = suite.hkdf_provider;
        let empty = hash.hash(&[]);
        let secret = hkdf.expander_for_okm(master).expand_block(&[
            &(len as u16).to_be_bytes(),
            &[(6 + label.len()) as u8],
            b"tls13 ",
            label,
            &[len as u8],
            empty.as_ref(),
        ]);
        let digest = hash.hash(context.unwrap_or_default());
        hkdf.expander_for_okm(&secret)
            .expand_slice(
                &[
                    &(output.len() as u16).to_be_bytes(),
                    &[14],
                    b"tls13 exporter",
                    &[len as u8],
                    digest.as_ref(),
                ],
                output,
            )
            .is_ok()
    }
}
