use alacritty_terminal::vte::Perform;

#[derive(Default)]
pub(super) struct DirectoryReport(pub Option<String>);

impl Perform for DirectoryReport {
    fn osc_dispatch(&mut self, params: &[&[u8]], _: bool) {
        let [b"7", uri] = params else { return };
        let Some(uri) = uri.strip_prefix(b"file://") else {
            return;
        };
        let Some(start) = uri.iter().position(|byte| *byte == b'/') else {
            return;
        };
        let mut path = Vec::new();
        let mut encoded = uri[start..].iter().copied();
        while let Some(byte) = encoded.next() {
            let value = if byte == b'%' {
                let mut hex = (&mut encoded).take(2);
                let Some(high) = hex.next().and_then(|b| (b as char).to_digit(16)) else {
                    return;
                };
                let Some(low) = hex.next().and_then(|b| (b as char).to_digit(16)) else {
                    return;
                };
                (high * 16 + low) as u8
            } else {
                byte
            };
            if value.is_ascii_control() {
                return;
            }
            path.push(value);
        }
        if path.len() <= 4096
            && let Ok(path) = String::from_utf8(path)
        {
            self.0 = Some(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_osc_directory_report_is_decoded_and_validated() {
        let mut parser = alacritty_terminal::vte::Parser::new();
        let mut report = DirectoryReport::default();
        parser.advance(&mut report, b"output\x1b]7;file://remote/home/a%");
        assert!(report.0.is_none());
        parser.advance(&mut report, b"20b\x1b\\");
        assert_eq!(report.0.take().as_deref(), Some("/home/a b"));
        parser.advance(&mut report, b"\x1b]7;file:///tmp/%00\x07");
        assert!(report.0.is_none());
    }
}
