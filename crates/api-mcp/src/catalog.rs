//! The schema as SDL, cut once into what `introspect_schema` hands out.
//!
//! Built from the schema's own registry rather than from an introspection query, so it holds
//! whether or not a request may introspect: `/graphql` refuses introspection in a release
//! build, and an assistant still reads the schema here.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use async_graphql::parser::types::{
    FieldDefinition, InputValueDefinition, TypeKind, TypeSystemDefinition,
};
use async_graphql::parser::{parse_schema, Positioned};
use klapz_api::ApiSchema;

/// The roots whose fields the overview lists.
const ROOTS: [&str; 2] = ["Query", "Mutation"];

/// How many names a miss suggests.
const SUGGESTIONS: usize = 8;

#[derive(Debug)]
pub struct SchemaCatalog {
    overview: String,
    /// Each definition by name, directives as `@name`.
    definitions: HashMap<String, Definition>,
}

#[derive(Debug)]
struct Definition {
    sdl: String,
    /// The lines opening the definition, which a single field is shown inside.
    header: String,
    /// Each field's SDL, for `Type.field`; empty for a definition without fields.
    fields: BTreeMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
#[error("the schema's own SDL does not parse: {0}")]
pub struct CatalogError(#[from] async_graphql::parser::Error);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LookupError {
    #[error("no type or directive is named `{name}`{}", suggestion(.near))]
    UnknownType { name: String, near: Vec<String> },
    #[error("`{owner}` has no field `{field}`{}", suggestion(.near))]
    UnknownField {
        owner: String,
        field: String,
        near: Vec<String>,
    },
}

fn suggestion(near: &[String]) -> String {
    if near.is_empty() {
        String::new()
    } else {
        format!(". Close names: {}", near.join(", "))
    }
}

impl SchemaCatalog {
    /// # Errors
    ///
    /// [`CatalogError`] when the SDL the schema exports does not parse, which a test rules out.
    pub fn new(schema: &ApiSchema) -> Result<Self, CatalogError> {
        Self::from_sdl(&schema.sdl())
    }

    fn from_sdl(sdl: &str) -> Result<Self, CatalogError> {
        let document = parse_schema(sdl)?;
        let lines: Vec<&str> = sdl.lines().collect();
        let starts: Vec<usize> = document.definitions.iter().map(start_line).collect();
        let mut definitions = HashMap::new();
        let mut overview = String::from(
            "# The roots of the klapz API, each field under the first line of its description.\n\
             # `introspect_schema` with a type's name gives its whole SDL, and with\n\
             # `Query.field` or `Mutation.field` one field with every argument described.\n",
        );
        for (index, definition) in document.definitions.iter().enumerate() {
            let first = starts[index];
            let last = starts.get(index + 1).map_or(lines.len(), |next| next - 1);
            let (name, spans) = match definition {
                TypeSystemDefinition::Schema(_) => ("schema".to_owned(), None),
                TypeSystemDefinition::Directive(directive) => {
                    (format!("@{}", directive.node.name.node), None)
                }
                TypeSystemDefinition::Type(ty) => {
                    let name = ty.node.name.node.to_string();
                    let spans = match &ty.node.kind {
                        TypeKind::Object(object) => {
                            if ROOTS.contains(&name.as_str()) {
                                overview.push('\n');
                                write_root(&mut overview, &name, &object.fields);
                            }
                            Some(field_spans(&object.fields))
                        }
                        TypeKind::Interface(interface) => Some(field_spans(&interface.fields)),
                        TypeKind::InputObject(input) => Some(input_spans(&input.fields)),
                        _ => None,
                    };
                    (name, spans)
                }
            };
            let (header, fields) = match spans {
                Some(spans) => cut_fields(&lines, first, last, &spans),
                None => (String::new(), BTreeMap::new()),
            };
            definitions.insert(
                name,
                Definition {
                    sdl: block(&lines, first, last),
                    header,
                    fields,
                },
            );
        }
        Ok(Self {
            overview,
            definitions,
        })
    }

    /// The root types with their fields, briefly.
    pub fn overview(&self) -> &str {
        &self.overview
    }

    /// One type's or directive's SDL, or with `Type.field` one field of it inside its type.
    ///
    /// # Errors
    ///
    /// [`LookupError`] naming what is missing and the names closest to it.
    pub fn lookup(&self, name: &str) -> Result<String, LookupError> {
        let name = name.trim();
        let (type_name, field) = match name.split_once('.') {
            Some((owner, field)) => (owner.trim(), Some(field.trim())),
            None => (name, None),
        };
        let Some(definition) = self.definitions.get(type_name) else {
            return Err(LookupError::UnknownType {
                name: type_name.to_owned(),
                near: closest(type_name, self.definitions.keys()),
            });
        };
        let Some(field) = field else {
            return Ok(definition.sdl.clone());
        };
        match definition.fields.get(field) {
            Some(sdl) => Ok(format!("{}\n{sdl}\n}}", definition.header)),
            None => Err(LookupError::UnknownField {
                owner: type_name.to_owned(),
                field: field.to_owned(),
                near: closest(field, definition.fields.keys()),
            }),
        }
    }
}

/// The first line of a definition, its description included; 1-based, as the parser counts.
fn start_line(definition: &TypeSystemDefinition) -> usize {
    match definition {
        TypeSystemDefinition::Schema(schema) => schema.pos.line,
        TypeSystemDefinition::Type(ty) => ty.pos.line,
        TypeSystemDefinition::Directive(directive) => directive.pos.line,
    }
}

/// Lines `first..=last`, 1-based, without the blank lines that separate definitions.
fn block(lines: &[&str], first: usize, last: usize) -> String {
    let slice = lines
        .get(first.saturating_sub(1)..last.min(lines.len()))
        .unwrap_or_default();
    let end = slice
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(0, |last| last + 1);
    slice[..end].join("\n")
}

fn field_spans(fields: &[Positioned<FieldDefinition>]) -> Vec<(String, usize)> {
    fields
        .iter()
        .map(|field| (field.node.name.node.to_string(), field.pos.line))
        .collect()
}

fn input_spans(fields: &[Positioned<InputValueDefinition>]) -> Vec<(String, usize)> {
    fields
        .iter()
        .map(|field| (field.node.name.node.to_string(), field.pos.line))
        .collect()
}

/// Cuts a type spanning `first..=last` into its opening lines and its fields, each field
/// running to the next one and the last to the closing brace.
fn cut_fields(
    lines: &[&str],
    first: usize,
    last: usize,
    spans: &[(String, usize)],
) -> (String, BTreeMap<String, String>) {
    let closing = (first..=last.min(lines.len()))
        .rev()
        .find(|line| lines[line - 1].trim() == "}")
        .unwrap_or(last);
    let header = spans
        .first()
        .map_or_else(String::new, |(_, start)| block(lines, first, start - 1));
    let fields = spans
        .iter()
        .enumerate()
        .map(|(index, (name, start))| {
            let end = spans
                .get(index + 1)
                .map_or(closing - 1, |(_, next)| next - 1);
            (name.clone(), block(lines, *start, end))
        })
        .collect();
    (header, fields)
}

/// A root type, each field on one line under the first line of its description.
fn write_root(out: &mut String, name: &str, fields: &[Positioned<FieldDefinition>]) {
    let _ = writeln!(out, "type {name} {{");
    for field in fields {
        let field = &field.node;
        if let Some(summary) = field
            .description
            .as_ref()
            .and_then(|description| description.node.lines().next())
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let _ = writeln!(out, "\t\"{}\"", escape(summary));
        }
        let _ = write!(out, "\t{}", field.name.node);
        if !field.arguments.is_empty() {
            let arguments: Vec<String> = field
                .arguments
                .iter()
                .map(|argument| {
                    let argument = &argument.node;
                    match &argument.default_value {
                        Some(default) => format!(
                            "{}: {} = {}",
                            argument.name.node, argument.ty.node, default.node
                        ),
                        None => format!("{}: {}", argument.name.node, argument.ty.node),
                    }
                })
                .collect();
            let _ = write!(out, "({})", arguments.join(", "));
        }
        let _ = writeln!(out, ": {}", field.ty.node);
    }
    out.push_str("}\n");
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The names that contain the one asked for or that it contains, ignoring case: an assistant
/// asking for `movie` finds `Movie` and `MovieConnection`.
fn closest<'a>(asked: &str, names: impl Iterator<Item = &'a String>) -> Vec<String> {
    let asked = asked.to_ascii_lowercase();
    if asked.is_empty() {
        return Vec::new();
    }
    let mut near: Vec<&String> = names
        .filter(|name| {
            let name = name.to_ascii_lowercase();
            name.contains(&asked) || asked.contains(&name)
        })
        .collect();
    near.sort_by_key(|name| (name.len().abs_diff(asked.len()), name.as_str()));
    near.into_iter().take(SUGGESTIONS).cloned().collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const SDL: &str = r#""""
A film.
"""
type Movie {
	"""
	Its title.

	As shown.
	"""
	title: String!
	year: Int
}

type Query {
	"""
	Finds films.
	Second line.
	"""
	movies(first: Int = 10, title: String): [Movie!]!
	"""
	A "quoted" one.
	"""
	movie(id: ID!): Movie
}

input MovieInput {
	title: String!
}

directive @specifiedBy(url: String!) on SCALAR
schema {
	query: Query
}
"#;

    #[test]
    fn a_type_is_its_whole_definition_description_included() {
        let catalog = SchemaCatalog::from_sdl(SDL).unwrap();
        assert_eq!(
            catalog.lookup("Movie").unwrap(),
            "\"\"\"\nA film.\n\"\"\"\ntype Movie {\n\t\"\"\"\n\tIts title.\n\n\tAs shown.\n\t\"\"\"\n\ttitle: String!\n\tyear: Int\n}"
        );
        assert_eq!(
            catalog.lookup("MovieInput").unwrap(),
            "input MovieInput {\n\ttitle: String!\n}"
        );
        assert_eq!(
            catalog.lookup("@specifiedBy").unwrap(),
            "directive @specifiedBy(url: String!) on SCALAR"
        );
    }

    #[test]
    fn a_field_comes_inside_its_type() {
        let catalog = SchemaCatalog::from_sdl(SDL).unwrap();
        assert_eq!(
            catalog.lookup("Movie.title").unwrap(),
            "\"\"\"\nA film.\n\"\"\"\ntype Movie {\n\t\"\"\"\n\tIts title.\n\n\tAs shown.\n\t\"\"\"\n\ttitle: String!\n}"
        );
        assert_eq!(
            catalog.lookup(" Query.movie ").unwrap(),
            "type Query {\n\t\"\"\"\n\tA \"quoted\" one.\n\t\"\"\"\n\tmovie(id: ID!): Movie\n}"
        );
        assert_eq!(
            catalog.lookup("Movie.year").unwrap(),
            "\"\"\"\nA film.\n\"\"\"\ntype Movie {\n\tyear: Int\n}"
        );
    }

    #[test]
    fn the_overview_lists_root_fields_on_one_line_each() {
        let catalog = SchemaCatalog::from_sdl(SDL).unwrap();
        let roots = catalog.overview().split_once("\n\n").unwrap().1;
        assert_eq!(
            roots,
            "type Query {\n\t\"Finds films.\"\n\tmovies(first: Int = 10, title: String): [Movie!]!\n\t\"A \\\"quoted\\\" one.\"\n\tmovie(id: ID!): Movie\n}\n"
        );
    }

    #[test]
    fn a_miss_names_what_is_close() {
        let catalog = SchemaCatalog::from_sdl(SDL).unwrap();
        assert_eq!(
            catalog.lookup("movie"),
            Err(LookupError::UnknownType {
                name: "movie".to_owned(),
                near: vec!["Movie".to_owned(), "MovieInput".to_owned()],
            })
        );
        assert_eq!(
            catalog.lookup("Movie.titl"),
            Err(LookupError::UnknownField {
                owner: "Movie".to_owned(),
                field: "titl".to_owned(),
                near: vec!["title".to_owned()],
            })
        );
    }
}
