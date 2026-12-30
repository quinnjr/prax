# Schema Field Blocks — Design

> Makes `.prax` schema files fit a 100-column line limit by letting a field,
> enum variant or model-level attribute spread its attributes over several
> lines. Additive: every schema that parses today parses unchanged.

## 1. Problem

The grammar ties a field and all of its attributes to one physical line:

```pest
field_def = { identifier ~ field_type ~ field_attribute* }
WHITESPACE = _{ " " | "\t" }          // a newline is never whitespace
```

Attribute arguments cannot wrap either, because `attribute_args`,
`field_ref_list` and `array_literal` contain no `NEWLINE`. So neither of
these lines can be broken today:

```prax
author User @relation(fields: [authorId], references: [id], onDelete: Cascade, onUpdate: Restrict, deferrable: Deferred)

@@index([embedding], type: Hnsw, ops: Cosine, m: 32, ef_construction: 128, name: "doc_embedding_cosine_idx")
```

Each attribute added to the language (index options, `deferrable`,
`@generated`, validators, and constraint expressions such as a `@check`)
makes these lines longer. `prax format` has no way to shorten them; it
prints every field on one line (`prax-cli/src/commands/format.rs`,
`format_model`).

## 2. Goals

- A field whose attributes do not fit on one line can be written as a
  **field block**: one attribute per line, no `@` sigil.
- An attribute whose arguments do not fit on one line can put its named
  arguments in a **named-argument block**, one per line.
- Lists and parenthesised arguments may wrap.
- `prax format` enforces a 100-column limit by choosing between the inline
  and block forms.
- No change to the AST, so the validator, codegen, typegen, importers and
  the migration diff are untouched.

## 3. Non-goals

- Removing or deprecating the inline `@attr` form. Short fields keep it, and
  it stays the canonical form for any field that fits.
- New attributes. This spec adds no attribute; it changes how existing and
  future ones are laid out. (`@check` is not on `develop` at the time of
  writing; when it lands it gets the block form with no extra work.)
- Changes to `datasource`, `generator`, `serverGroup`, `server`, `policy` or
  `@@sql` blocks. They are already one item per line.
- Preserving `//` comments through `prax format`. The formatter already
  drops them (see the header of `format.rs`); that limitation is unchanged.
  (`///` documentation is kept: see §7.1.)
- A configurable width. The limit is fixed at 100 columns, the same as the
  project's Rust code.

## 4. Syntax

### 4.1 Clauses

A **clause** is an attribute written without its sigil. It is the unit that
field blocks and model-level attributes are built from.

```
clause := name
        | name args                  // arguments, comma separated, no parens
        | name ( args )              // arguments in parens, as today
        | any of the above, then { named-argument block }
```

`name` is the existing `attribute_name` (so `db.VarChar` and
`validate.email` are names). `args` is the existing argument list:
positional values first, then `key: value` pairs.

| Inline attribute                         | Clause                             |
|------------------------------------------|------------------------------------|
| `@unique`                                | `unique`                           |
| `@map("email_address")`                  | `map "email_address"`              |
| `@default(now())`                        | `default now()`                    |
| `@db.VarChar(255)`                       | `db.VarChar(255)`                  |
| `@relation("Manager", fields: [mgrId])`  | `relation "Manager", fields: [mgrId]` |

The parser tells `default now()` (name, then a function-call value) from
`db.VarChar(255)` (name, then parenthesised arguments) by what follows the
name: an opening paren directly after the name starts an argument list.

### 4.2 Named-argument blocks

A clause may end with a brace block holding named arguments, one per line.
The colon is kept so a named argument is spelled the same way everywhere.

```prax
relation {
  fields:     [authorId]
  references: [id]
  onDelete:   Cascade
  onUpdate:   Restrict
  deferrable: Deferred
}
```

Positional arguments stay on the clause line:

```prax
relation "EmployeeManager" {
  fields:     [managerId]
  references: [id]
}
```

A trailing comma after an entry is accepted and ignored. A named argument
given both on the clause line and in the block is an error.

### 4.3 Field blocks

A field takes **either** inline attributes **or** a block of clauses.

```prax
model Post {
  id        Int      @id @auto
  title     String
  createdAt DateTime @default(now())

  slug String {
    unique
    map "url_slug"
    db.VarChar(255)
    validate.slug
  }

  author User {
    relation {
      fields:     [authorId]
      references: [id]
      onDelete:   Cascade
      onUpdate:   Restrict
      deferrable: Deferred
    }
  }
}
```

- One clause per line, always: everything after the name on a line is that
  clause's arguments, separated by commas, and they must end the line (or
  be followed by a block): `generated "x" stored` on one line is a syntax
  error, not two attributes. A bare argument cannot be a lone name
  either: `id auto` could be `id(auto)` or two attributes, so it is
  refused, and a name as an argument takes parentheses,
  `default(ACTIVE)`. The same rule keeps `@@fulltext name String`
  on one line reading as an attribute and a field, as it did before.
  In an enum, where the next member is a bare name, bare arguments after
  `@@` cannot start with one (`@@x(Name)`), and `@@deprecated User` on
  one line is refused as ambiguous rather than read either way. That
  line parsed in 0.18 as an attribute and a variant: the one existing
  form that no longer parses.
- A block holding a single clause may be written on one line
  (`slug String { unique }`, `{ map("x") }`); the formatter never emits
  that. Bare arguments are refused on the closing brace's line, where
  `{ id auto }` would read as `id(auto)`.
- Mixing the two forms on one field (`slug String @unique { ... }`) is an
  error.
- An `@` inside a field block is an error whose message says to drop it.
- An empty block (`slug String { }`) is accepted and means no attributes.

Field blocks apply wherever a field is declared: `model`, `view` and `type`
bodies. Enum variants take the same block:

```prax
enum Status {
  Active
  Suspended {
    map "suspended_by_admin"
  }
}
```

### 4.4 Model-level attributes

Model-level attributes keep the `@@` sigil. A bare clause in a model body
cannot be told from a field: `search english` reads as a field named
`search` of type `english`. After the sigil, the syntax is a clause, so the
parens become optional and the named-argument block is available:

```prax
model Document {
  id        Int    @id @auto
  embedding Vector @dim(1536)

  @@index([embedding], type: Hnsw)          // unchanged, still valid

  @@index [embedding] {
    type:            Hnsw
    ops:             Cosine
    m:               32
    ef_construction: 128
    name:            "doc_embedding_cosine_idx"
  }
}
```

This applies to `@@` attributes in `model`, `view`, `enum` and
`serverGroup` bodies.

### 4.5 Wrapping inside brackets and parens

Newlines are allowed inside `( ... )` and `[ ... ]` in attribute arguments,
with an optional trailing comma, in both the inline and clause forms:

```prax
@@unique([
  tenantId,
  organizationId,
  externalReference,
])
```

### 4.6 Long strings

`attribute_value` gains the existing triple-quoted `multiline_string`
(today only `@@sql` accepts it), so an expression can span lines:

```prax
total Decimal {
  generated """
    (unit_price * quantity)
      - coalesce(discount, 0)
  """
  stored
}
```

The content is kept verbatim, newlines and indentation included, exactly as
`@@sql` keeps it today. It is **not** trimmed or re-indented, because
expression text is compared by the migration diff and changing it would
produce a spurious migration. Rewriting an existing one-line expression as
a multi-line one therefore changes its text; whether the diff treats that as
a change is the same question as editing the expression's whitespace today.

## 5. Grammar changes (`prax-schema/src/parser/prax.pest`)

Sketch; rule names are final, exact `NEWLINE` placement is settled in the
implementation plan.

```pest
field_def       = { identifier ~ field_type ~ (clause_block | field_attribute*) }
enum_variant    = { identifier ~ (clause_block | field_attribute*) }
model_attribute = { "@@" ~ clause }

clause_block = { "{" ~ NEWLINE* ~ (clause ~ NEWLINE*)* ~ "}" }
clause       = { at_sigil? ~ attribute_name ~ (attribute_args | bare_args)? ~ named_block? }
bare_args    = { attribute_arg ~ ("," ~ attribute_arg)* }
named_block  = { "{" ~ NEWLINE* ~ (attribute_arg ~ ","? ~ NEWLINE*)* ~ "}" }

// NEWLINE* added after "(" / "[" / "," and before ")" / "]", plus an
// optional trailing comma, as `extension_array` already does:
attribute_args = { ... }
field_ref_list = { ... }
array_literal  = { ... }
function_call  = { ... }

attribute_value = { multiline_string | function_call | ... }   // new first alternative
```

`field_attribute` (`"@" ~ attribute_name ~ attribute_args?`) is unchanged,
so inline attributes parse exactly as before.

The grammar is deliberately wider than the language in three places, so
that the parser can reject the input with a message of its own instead of
a generic "expected ..." (§6): `field_def` accepts inline attributes
followed by a block, `clause` accepts a leading `@`, and `named_block`
accepts a positional entry.

## 6. Parser and AST

**The AST does not change.** `parse_field`, `parse_enum_variant` and the
model-attribute path desugar every clause into the existing
`Attribute { name, args, span }`:

- positional and named arguments from the clause line, in order, then
- named arguments from the named-argument block, in order.

`span` covers the whole clause, including a named-argument block. Whether a
field was written inline or as a block is not recorded; the two spellings
of one field produce equal ASTs apart from spans.

Consequences:

- `prax-schema` validator, `prax-codegen`, `prax-typegen`, `prax-import`,
  `prax-migrate` (diff, introspection) and `prax-redb` need no change.
- The `prax_schema!`-style proc-macros accept the new syntax as soon as
  `prax-schema` does.

New parse errors, each with a span and an actionable message
(`SchemaError`, via `syntax_error`):

| Input                                   | Message says                                   |
|-----------------------------------------|------------------------------------------------|
| `@unique` inside a field block          | drop the `@` inside a block                    |
| `slug String @unique { map "x" }`       | use inline attributes or a block, not both     |
| `fields:` on the clause line and in the block | argument `fields` is given twice          |
| positional value inside a named-argument block | only `key: value` entries are allowed here |

## 7. Formatter (`prax-cli/src/commands/format.rs`)

`prax format` produces one canonical layout from the AST. Because the AST
does not record the author's layout, the formatter decides it by width
alone; a hand-written block whose field fits inline is collapsed back to
one line. This is the rustfmt/gofmt model: one schema, one layout.

Width limit: 100 columns, counted in characters, indentation included.

**Fields** (`model`, `view`, `type`) and **enum variants**:

1. Render the inline form. If it fits, emit it.
2. Otherwise emit a field block, one clause per line. A member with a
   triple-quoted value is a block too, whatever its width.
3. Name and type columns are padded across the inline fields of a body
   only. A block field is written `name Type {` with single spaces, and is
   set off by a blank line before and after. A field can also overflow
   only through the padding another field sets: fields leave the columns
   one at a time, longest first, until the rest fit, and one that fits on
   a line with single spaces is written that way rather than as a block.
4. No trailing padding: a field with no attributes ends at its type.

**Clauses** (inside a field block, and after `@@`):

1. Attributes whose name contains a dot (`db.*`, `validate.*`) keep
   parens: `db.VarChar(255)`. All others drop them: `map "x"`.
2. If the clause fits on its line, emit it on one line.
3. Otherwise move its named arguments into a named-argument block, one per
   line, with values aligned. Only when no name repeats (a block refuses
   that; inline it parses) and every positional argument comes before
   every named one: the block is read back after the clause line,
   so any other order would be changed by it.
4. Otherwise write every argument on a line of its own inside parens; an
   attribute whose only argument is a list wraps the list itself,
   `@@unique([` ... `])`. A list inside either layout that is still too
   long is wrapped one item per line with a trailing comma (§4.5).
5. A lone argument that is not a list cannot be broken up, so it stays on
   one line however long it is.

**Model-level attributes** with no named-argument block keep today's
spelling, `@@index([a, b])`, so formatting an existing short schema is a
no-op.

**Strings** are never re-wrapped. A string containing a newline is emitted
triple-quoted; any other string is emitted double-quoted. A single-line
string longer than the limit is the one case where the formatter leaves a
line over 100 columns.

`prax format --check` fails on a file that the rules above would change,
which is how the limit is enforced in CI.

**Other emitters.** Code in `prax-cli` that writes schema text obeys the
same limit:

- `schema_from_db.rs` (`prax db pull`) already writes models, enums and
  views through `format_model` / `format_enum` / `format_view`.
- `import.rs` (`prax import`) builds its text by hand and then passes it
  through `format::reformat`, so imported schemas come out in the
  formatter's layout. Text the formatter cannot parse is written as it is.
- `timescale_pull.rs` builds `@@timescale.*` lines from argument strings;
  `format::model_attribute_line` writes them one argument to a line past
  the limit.

### 7.1 Defects fixed alongside

Enforcing a width means running `prax format` over every schema, which
made three existing defects matter. They are fixed on this branch:

- `format_schema` wrote only the datasource, generators, enums, models,
  views and types, so `policy`, `serverGroup` and top-level `@@sql` blocks
  were deleted from a formatted file. It now writes them: server groups
  after the generators, policies after the types, raw SQL last.
- The grammar's `documentation` rule never matched: `//` comments are
  skipped before any rule is tried, and `///` is one. No item ever had
  documentation, so `prax format` deleted doc comments and generated code
  carried none. Documentation is now read from the source: the nearest run
  of `///` lines above an item, with only blank lines between
  (`leading_documentation` in `parser/mod.rs`; a `//` line between, such
  as a commented-out item, detaches it), for models, enums, types,
  views, server groups, policies, fields and variants. A line keeps its
  indentation past `/// ` through the formatter and into generated
  rustdoc, which is emitted as `cfg_attr(not(doctest), doc = ...)` so a
  schema comment never becomes a doctest in the user's crate. Tag lines are directives, so rustdoc and GraphQL
  descriptions leave them out; JSDoc keeps them, tags being its own
  syntax. Now that documentation reaches them, the TypeScript generator
  escapes `*/` and the GraphQL plugin writes a `@deprecated` reason as an
  escaped string.
- A model field with no attributes was written with trailing padding.

## 8. Compatibility and release

- Purely additive: every existing `.prax` file parses to the same AST. No
  deprecation, no migration step.
- Running `prax format` on an existing schema changes only fields and
  model-level attributes that exceed 100 columns.
- A schema that uses blocks does not parse with prax 0.18 or earlier.
- Running `prax format` on a schema formatted by 0.18 also removes the
  trailing padding after fields without attributes.
- Ships in the next minor release. CHANGELOG, README and `TODO.md` are
  updated. The docs gain the block form on `schema/fields` (the main
  section), `schema/attributes` (model-level attributes),
  `schema/relations` and `schema/enums`.

## 9. Testing

`prax-schema` (unit, in `parser/mod.rs`):

- Each clause form: bare, bare arguments, parenthesised arguments, with a
  named-argument block, with positional arguments plus a block.
- Equivalence: for a table of attributes, the inline and block spellings
  parse to equal ASTs once spans are cleared.
- Field blocks in `model`, `view`, `type`; variant blocks in `enum`;
  `@@` clauses in `model`, `view`, `enum`, `serverGroup`.
- Wrapped lists and argument lists, with and without a trailing comma.
- Triple-quoted values keep their content byte for byte.
- Each error in §6, asserting the variant, the span and the message.
- Every existing parser test and `.prax` fixture passes unmodified.
- Property test: any identifier/type/attribute combination generated in
  inline form re-parses equal after being printed in block form.

`prax-cli`:

- Formatter chooses inline at exactly 100 columns and block at 101.
- Formatter is idempotent: `format(format(x)) == format(x)`.
- Round trip: `parse(format(x))` equals `parse(x)` once spans are cleared,
  over every fixture and docs example.
- Property test: no emitted line exceeds 100 columns unless it holds a
  single-line string that alone exceeds the remaining width.
- `prax format --check` exits non-zero on an over-long inline field.
- Every `.prax` file in the repository survives formatting: same schema,
  idempotent, within 100 columns.
- `model_attribute_line` and `reformat`, the two entry points for
  emitters that build text by hand.
- Policies, raw SQL, server groups and `///` documentation are written
  back unchanged.

## 10. Decisions

1. **The formatter is canonical** (§7): it collapses a hand-written block
   that fits on one line. Honouring the author's choice instead would mean
   recording the layout on `Field`/`Attribute`, which gives up the
   "AST does not change" property.
2. **Model-level attributes keep `@@`** (§4.4), because a bare clause in a
   model body is ambiguous with a field.
3. **Relation arguments sit in a `relation { ... }` clause** (§4.3) rather
   than directly in the field block, so that every clause maps to one
   attribute by one rule and no attribute needs special parsing.
