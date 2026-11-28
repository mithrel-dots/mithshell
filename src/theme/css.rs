//! Read top-level GTK color definitions and (for GPUI) ordinary CSS rules.
//! Tree-sitter keeps quoted strings, comments and unsupported nested at-rules
//! from leaking declarations into unrelated controls.
use std::collections::HashMap;
#[cfg(feature = "gpui-shell")]
use tree_sitter::Node;
use tree_sitter::Parser;

#[cfg(feature = "gpui-shell")]
mod imports;

#[cfg(feature = "gpui-shell")]
pub(crate) type Declarations = Vec<(String, String)>;

#[derive(Default)]
pub(crate) struct Sheet {
    pub names: HashMap<String, String>,
    #[cfg(feature = "gpui-shell")]
    pub rules: Vec<(Vec<String>, Declarations)>,
}

// Adapt the two GTK-only tokens to CSS grammar without moving any byte
// offsets. Leave at-rules, quoted strings and escapes intact; comments are
// whitespace even when they appear inside a declaration or selector.
fn css_syntax(css: &str) -> (String, Vec<u8>) {
    let input = css.as_bytes();
    let mut source = input.to_vec();
    let mut syntax = source.clone();
    let mut quote = None;
    let mut start = true;
    let mut i = 0;
    while i < input.len() {
        let c = input[i];
        if let Some(end) = quote {
            if c == b'\\' {
                i += 1;
            } else if c == end {
                quote = None;
            }
        } else if input[i..].starts_with(b"/*") {
            let end = css[i + 2..].find("*/").map_or(input.len(), |j| i + j + 4);
            source[i..end].fill(b' ');
            syntax[i..end].fill(b' ');
            i = end;
            continue;
        } else if !c.is_ascii_whitespace() {
            if matches!(c, b'\'' | b'"') {
                quote = Some(c);
            }
            if c == b'@' {
                if !start {
                    syntax[i] = b'-';
                } else if input[i..].starts_with(b"@define-color")
                    && input.get(i + 13).is_some_and(u8::is_ascii_whitespace)
                {
                    syntax[i..i + 13].copy_from_slice(b"--define-col:");
                }
            }
            start = matches!(c, b';' | b'{' | b'}');
        }
        i += 1;
    }
    (
        String::from_utf8(source).expect("comments replaced with ASCII"),
        syntax,
    )
}

impl Sheet {
    pub fn parse(css: &str, _read_rules: bool) -> Self {
        let mut sheet = Self::default();
        sheet.parse_into(css, _read_rules, |_, _| {});
        sheet
    }

    fn parse_into(
        &mut self,
        css: &str,
        _read_rules: bool,
        mut import: impl FnMut(&mut Self, &str),
    ) {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_css::LANGUAGE.into())
            .expect("CSS grammar");
        let (css, syntax) = css_syntax(css);
        let tree = parser.parse(syntax, None).expect("CSS tree");
        for node in tree.root_node().named_children(&mut tree.walk()) {
            let source = &css[node.byte_range()];
            if node.kind() == "import_statement" && !node.has_error() {
                import(self, source);
                continue;
            }
            if node.kind() == "declaration"
                && let Some(rest) = source.strip_prefix("@define-color")
                && rest.starts_with(char::is_whitespace)
                && let Some((name, value)) = rest
                    .trim()
                    .trim_end_matches(';')
                    .split_once(char::is_whitespace)
            {
                self.names.insert(name.into(), value.trim().into());
            }
            #[cfg(feature = "gpui-shell")]
            if _read_rules {
                self.read_rule(node, &css);
                // GTK's user CssProvider leaves prefers-color-scheme at its
                // default (light), independently of the engine palette.
                if node.kind() == "media_statement"
                    && node.named_child_count() == 2
                    && let Some(query) = node.named_child(0)
                    && query.kind() == "feature_query"
                    && let Some((name, value)) = css[query.byte_range()]
                        .trim_start_matches('(')
                        .trim_end_matches(')')
                        .split_once(':')
                    && name.trim() == "prefers-color-scheme"
                    && value.trim() == "light"
                    && let Some(block) = node.named_child(1)
                {
                    for rule in block.named_children(&mut block.walk()) {
                        self.read_rule(rule, &css);
                    }
                }
            }
        }
    }

    #[cfg(feature = "gpui-shell")]
    fn read_rule(&mut self, node: Node<'_>, css: &str) {
        if node.kind() != "rule_set" {
            return;
        }
        let (Some(selectors), Some(block)) = (node.named_child(0), node.named_child(1)) else {
            return;
        };
        if selectors.kind() != "selectors" || selectors.has_error() || block.kind() != "block" {
            return;
        }
        let mut properties = Vec::new();
        for decl in block.named_children(&mut block.walk()) {
            if decl.kind() != "declaration"
                || decl.has_error()
                || decl
                    .named_children(&mut decl.walk())
                    .any(|n| n.kind() == "important")
            {
                continue;
            }
            let Some((key, value)) = css[decl.byte_range()].split_once(':') else {
                continue;
            };
            properties.push((key.trim().into(), value.trim_end_matches(';').trim().into()));
        }
        let list = selectors
            .named_children(&mut selectors.walk())
            .map(|n| css[n.byte_range()].to_owned())
            .collect();
        self.rules.push((list, properties));
    }
}

#[cfg(all(test, feature = "gpui-shell"))]
mod tests {
    use super::Sheet;

    #[test]
    fn color_scheme_uses_the_gtk_user_provider_default_in_source_order() {
        let sheet = Sheet::parse(
            ".first { color: black; }
             @media ( prefers-color-scheme : light ) { .light { color: red; } }
             @media (prefers-color-scheme: dark) { .dark { color: blue; } }
             @media (prefers-color-scheme: light), print { .either { color: white; } }
             .last { color: green; }",
            true,
        );
        let selectors: Vec<_> = sheet
            .rules
            .iter()
            .map(|(list, _)| list[0].as_str())
            .collect();
        assert_eq!(selectors, [".first", ".light", ".last"]);
    }
}
