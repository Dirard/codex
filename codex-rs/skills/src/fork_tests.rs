use pretty_assertions::assert_eq;

use super::WORKFLOW_SKILL_NAME;
use super::system_skill_file;
use crate::parse_skill_frontmatter_metadata;
use crate::parse_skill_metadata;

/// Every file of the bundled package with its path under the bundled directory.
fn package_files() -> Vec<(String, &'static str)> {
    fn collect(dir: &'static include_dir::Dir<'static>, files: &mut Vec<(String, &'static str)>) {
        for entry in dir.entries() {
            match entry {
                include_dir::DirEntry::Dir(subdir) => collect(subdir, files),
                include_dir::DirEntry::File(file) => files.push((
                    file.path().to_string_lossy().replace('\\', "/"),
                    file.contents_utf8().expect("skill files are UTF-8"),
                )),
            }
        }
    }
    let dir = crate::SYSTEM_SKILLS_DIR
        .get_dir(WORKFLOW_SKILL_NAME)
        .expect("the workflow skill is bundled");
    let mut files = Vec::new();
    collect(dir, &mut files);
    files.sort();
    files
}

fn file(relative: &str) -> &'static str {
    system_skill_file(&format!("{WORKFLOW_SKILL_NAME}/{relative}"))
        .unwrap_or_else(|| panic!("{relative} is bundled"))
}

/// Whether `text` contains `word` with no letter or digit right before or after it.
fn contains_word(text: &str, word: &str) -> bool {
    let text = text.to_lowercase();
    let word = word.to_lowercase();
    text.match_indices(&word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// R2.2: the frontmatter names the skill like its folder and describes it in at most 400
/// characters without angle brackets; `agents/openai.yaml` keeps it out of the implicit
/// catalog (R3.1) and declares nothing else.
#[test]
fn workflow_skill_metadata_is_explicit_only() {
    let parsed = parse_skill_frontmatter_metadata(file("SKILL.md"), || {
        panic!("the frontmatter names the skill")
    })
    .expect("valid frontmatter");
    assert_eq!(parsed.name, WORKFLOW_SKILL_NAME);
    let description_chars = parsed.description.chars().count();
    assert!(description_chars <= 400, "{description_chars} characters");
    assert!(
        !parsed.description.contains(['<', '>']),
        "{}",
        parsed.description
    );

    let metadata = parse_skill_metadata(file("agents/openai.yaml")).expect("valid openai.yaml");
    let policy = metadata.policy.expect("a policy");
    assert_eq!(policy.allow_implicit_invocation, Some(false));
    assert!(policy.products.is_empty());
    assert!(metadata.interface.is_none());
    assert!(metadata.dependencies.is_none());
}

/// R2.3, R1.1: three text files and the metadata, without spaces in their paths (Bazel drops
/// such files). Each text file fits one read: `SKILL.md` within 9500 bytes, the API traps
/// within 4000 and the examples within 9500, together within 28 000. The first 1000 bytes of
/// `SKILL.md`, which every path shows, name both references and the last section, and the
/// file does end with that section.
#[test]
fn workflow_skill_fits_one_read_per_file() {
    let files = package_files();
    let paths = files
        .iter()
        .map(|(path, _)| path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            "write-workflow-scripts/SKILL.md",
            "write-workflow-scripts/agents/openai.yaml",
            "write-workflow-scripts/references/engine-traps.md",
            "write-workflow-scripts/references/examples.md",
        ]
    );
    assert!(!paths.iter().any(|path| path.contains(' ')), "{paths:?}");

    for (relative, limit) in [
        ("SKILL.md", 9_500),
        ("references/engine-traps.md", 4_000),
        ("references/examples.md", 9_500),
    ] {
        let bytes = file(relative).len();
        assert!(bytes <= limit, "{relative}: {bytes} bytes, limit {limit}");
    }
    let total = files.iter().map(|(_, text)| text.len()).sum::<usize>();
    assert!(total <= 28_000, "{total} bytes");

    let skill = file("SKILL.md");
    let opening = String::from_utf8_lossy(&skill.as_bytes()[..1_000]);
    for needle in [
        "`references/engine-traps.md`",
        "`references/examples.md`",
        "ends with section 8",
    ] {
        assert!(
            opening.contains(needle),
            "{needle:?} missing from {opening}"
        );
    }
    let last_section = skill
        .lines()
        .rfind(|line| line.starts_with("## "))
        .expect("SKILL.md has sections");
    assert!(last_section.starts_with("## 8. "), "{last_section}");
}

/// R2.1: the skill is the fork's own general text: no product or company names, and none of
/// the labels the tool description and other products use.
#[test]
fn workflow_skill_names_no_products_or_borrowed_labels() {
    for (path, text) in package_files() {
        for word in [
            "Claude",
            "Anthropic",
            "mr-agent",
            "Jira",
            "Dion",
            "GitLab",
            "loop until dry",
            "dry",
            "barrier smell",
            "barrier",
            "no silent caps",
        ] {
            assert!(!contains_word(text, word), "{word:?} in {path}");
        }
    }
    assert!(contains_word("Ask Claude.", "claude"));
    assert!(!contains_word("Claudette", "claude"));
}

#[test]
fn system_skill_file_reads_bundled_files_only() {
    assert!(file("SKILL.md").starts_with("---\nname: write-workflow-scripts\n"));
    assert_eq!(system_skill_file("write-workflow-scripts/missing.md"), None);
    assert_eq!(system_skill_file("write-workflow-scripts/references"), None);
}
