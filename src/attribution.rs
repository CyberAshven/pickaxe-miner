//! The attribution every copy of Pickaxe keeps (NOTICE, AGPL-3.0 section
//! 7(b)).

// What: the one attribution line, the upstream link and the license words
// shown in --help, --version, the terminal Help screen and the window's
// Updates panel.
// Why: the owner's rule (2026-12-12): attribution to CyberAshven with a link
// upstream is mandatory for anyone who conveys or modifies Pickaxe; NOTICE
// states it as an additional term under section 7(b) of the AGPL.
// Look here if: NOTICE and the shown attribution disagree, or a screen named
// in NOTICE stops showing it.
pub const AUTHOR: &str = "CyberAshven";
pub const UPSTREAM: &str = "https://github.com/CyberAshven/pickaxe-miner";
pub const LINE: &str =
    "Pickaxe Miner by CyberAshven · https://github.com/CyberAshven/pickaxe-miner";
pub const LICENSE: &str = "AGPL-3.0-only, no warranty; see LICENSE and NOTICE";
/// --help's closing lines.
pub const HELP: &str = concat!(
    "Pickaxe Miner by CyberAshven · https://github.com/CyberAshven/pickaxe-miner\n",
    "AGPL-3.0-only, no warranty; see LICENSE and NOTICE"
);
/// --version's text.
pub const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\nPickaxe Miner by CyberAshven · https://github.com/CyberAshven/pickaxe-miner\n",
    "AGPL-3.0-only, no warranty; see LICENSE and NOTICE"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_attribution_matches_notice() {
        let notice = include_str!("../NOTICE");
        assert!(LINE.starts_with("Pickaxe Miner by "));
        assert!(LINE.contains(AUTHOR) && LINE.contains(UPSTREAM));
        assert!(notice.contains("Pickaxe Miner by CyberAshven"));
        assert!(notice.contains(UPSTREAM));
        assert!(notice.contains("section 7(b)"));
        for text in [HELP, LONG_VERSION] {
            assert!(text.contains(LINE) && text.contains(LICENSE), "{text}");
        }
        // --help and --version print it.
        use clap::CommandFactory;
        let mut command = crate::cli::Cli::command();
        assert!(command.render_long_version().contains(LINE));
        assert!(command.render_long_help().to_string().contains(LINE));
    }
}
