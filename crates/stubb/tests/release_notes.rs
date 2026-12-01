//! Every release's notes have the shape `docs/releases/AGENTS.md` sets.

use std::path::Path;

/// The sections, in their order; a first release may add the last two.
const SECTIONS: [&str; 6] = [
    "Highlights",
    "Changes",
    "Fixes",
    "Upgrading",
    "Install",
    "Known limits",
];

#[test]
fn every_release_has_the_shape_its_notes_guide_sets() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/releases");
    let Ok(entries) = std::fs::read_dir(&folder) else {
        // Built from the published package, without the repository's docs.
        return;
    };
    let mut checked = 0;
    for entry in entries {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        if path.extension().is_none_or(|ext| ext != "md")
            || !name.starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        let notes = std::fs::read_to_string(&path).unwrap();
        assert!(
            !notes.trim_start().starts_with('#'),
            "{name}: starts with its one-sentence summary"
        );
        let positions: Vec<usize> = notes
            .lines()
            .filter(|line| line.starts_with('#'))
            .map(|heading| {
                let section = heading
                    .strip_prefix("## ")
                    .unwrap_or_else(|| panic!("{name}: only `## ` sections: {heading}"));
                SECTIONS
                    .iter()
                    .position(|known| *known == section)
                    .unwrap_or_else(|| panic!("{name}: unknown section {section}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{name}: sections out of order"
        );
        assert!(
            notes
                .trim_end()
                .lines()
                .last()
                .is_some_and(|line| line.starts_with("[Full changelog")),
            "{name}: ends with its full changelog link"
        );
        checked += 1;
    }
    assert!(checked > 0, "no release notes in {}", folder.display());
}
