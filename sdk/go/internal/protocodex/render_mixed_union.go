package protocodex

import (
	"bytes"
	"encoding/json"
	"fmt"
	"go/token"
	"sort"
	"strings"
)

// An untagged serde enum whose variants mix a named type with inline objects reaches the
// JSON schema as an anyOf of $ref and inline object branches: DynamicToolCallResponse is
// content items | structured content | an error message, and ThreadListItem is a
// ThreadItem | the same item with its images deferred. Such a definition renders as a
// typed union: one unexported field per variant (the $ref type, or a struct generated
// from the inline schema), a constructor and an accessor per variant, a MarshalJSON that
// emits the chosen variant and an UnmarshalJSON that picks the variant the way serde
// does, keeping shapes no variant accepts in RawJSON.
//
// UnmarshalJSON picks a variant in two steps:
//   - A variant that requires a key no other variant defines (its selector) is chosen by
//     that key's presence, and its decode error is returned. When the schema adds a oneOf
//     of required-only branches (export.rs does for DynamicToolCallResponse), two
//     selectors in one object are an error, as in serde.
//   - The remaining variants are tried in schema order, as serde tries untagged variants.
//     A generated Go struct accepts more than its serde type where it merges the variants
//     of a tagged union into one field of type json.RawMessage. For the tags a later
//     variant also knows, those fields are decoded into the variant's own type first, so
//     that an item serde rejects, such as a userMessage with deferred image inputs, falls
//     through to the variant that accepts it. An inline variant that only matched through
//     its own RawJSON (an unknown tag) does not match.

// mixedUnionVariantLabels names the inline variants that require no key of their own to
// be named after, by union type name and anyOf branch index. Other such variants are
// named Variant<index>.
var mixedUnionVariantLabels = map[string]map[int]string{
	"ThreadListItem": {1: "Deferred"},
}

type mixedUnion struct {
	name     string
	variants []mixedUnionVariant
	// exclusive is set when the schema allows one selector key at most.
	exclusive bool
}

type mixedUnionVariant struct {
	label     string // accessor name and constructor suffix
	typeName  string // Go type of the variant
	fieldName string // unexported union field
	inline    bool
	schema    Schema // the inline schema, or the definition a $ref variant names
	// selectors are the required keys that no other variant defines.
	selectors []string
	// constFields maps a wire name to the compact JSON value the variant requires.
	constFields map[string]string
	// rawFallback reports whether an inline variant struct keeps unknown tags in RawJSON.
	rawFallback   bool
	discriminator string
	probes        []mixedUnionProbe
}

// mixedUnionProbe decodes one field into the type a tagged variant declares for it,
// because the merged Go struct holds that field as json.RawMessage.
type mixedUnionProbe struct {
	tag    string
	field  string
	goType string
}

// mixedRefObjectUnionBranches returns the anyOf branches of a definition that mixes $ref
// branches with inline object branches, and whether a oneOf of required-only branches
// makes the selector keys exclusive.
func mixedRefObjectUnionBranches(schema Schema) ([]Schema, bool, bool) {
	if len(schema.AnyOf) < 2 || schema.Ref != "" || schema.Type != "" || len(schema.Types) > 0 ||
		len(schema.Properties) > 0 || len(schema.AllOf) > 0 || len(schema.Enum) > 0 || schema.BooleanSchema != nil {
		return nil, false, false
	}
	exclusive := false
	if len(schema.OneOf) > 0 {
		for _, branch := range schema.OneOf {
			if !isRequiredOnlySchema(branch) {
				return nil, false, false
			}
		}
		exclusive = true
	}
	refs, inline := 0, 0
	for _, branch := range schema.AnyOf {
		if _, ok := branch.SingleRef(); ok {
			refs++
			continue
		}
		if isInlineObjectSchema(branch) {
			inline++
			continue
		}
		return nil, false, false
	}
	if refs == 0 || inline == 0 {
		return nil, false, false
	}
	return schema.AnyOf, exclusive, true
}

func isRequiredOnlySchema(schema Schema) bool {
	return len(schema.Required) > 0 && schema.BooleanSchema == nil && schema.Ref == "" &&
		schema.Type == "" && len(schema.Types) == 0 && len(schema.Properties) == 0 &&
		schema.Items == nil && len(schema.TupleItems) == 0 && schema.AdditionalProperties == nil && len(schema.AllOf) == 0 &&
		len(schema.AnyOf) == 0 && len(schema.OneOf) == 0 && len(schema.Enum) == 0 && len(schema.Const) == 0
}

func isInlineObjectSchema(schema Schema) bool {
	if schema.Ref != "" || schema.BooleanSchema != nil || len(schema.AllOf) > 0 {
		return false
	}
	if schema.Type == "object" {
		return true
	}
	return schema.Type == "" && len(schema.Types) == 0 && len(schema.Properties) > 0
}

func isObjectDefinition(schema Schema) bool {
	return schema.Type == "object" || len(schema.Properties) > 0 || oneOfObjectUnion(schema)
}

// renderMixedRefObjectUnion renders a mixed $ref/inline union and its inline variant
// structs. It reports false when a $ref branch does not name an object definition, so the
// caller keeps its json.RawMessage fallback.
func renderMixedRefObjectUnion(name string, branches []Schema, exclusive bool, names map[string]string, serdeShapes map[string]SerdeShape, bundle *SchemaBundle) (string, bool, error) {
	union, ok, err := buildMixedUnion(name, branches, exclusive, names, bundle)
	if err != nil || !ok {
		return "", ok, err
	}
	var b strings.Builder
	b.WriteString(renderMixedUnionType(union))
	for _, variant := range union.variants {
		if !variant.inline {
			continue
		}
		rendered, err := renderStruct(variant.typeName, variant.typeName, variant.schema, names, serdeShapes, bundle)
		if err != nil {
			return "", false, fmt.Errorf("%s variant %s: %w", name, variant.label, err)
		}
		b.WriteByte('\n')
		b.WriteString(rendered)
	}
	return b.String(), true, nil
}

func buildMixedUnion(name string, branches []Schema, exclusive bool, names map[string]string, bundle *SchemaBundle) (mixedUnion, bool, error) {
	union := mixedUnion{name: name, exclusive: exclusive}
	for index, branch := range branches {
		variant := mixedUnionVariant{schema: branch, inline: true, constFields: map[string]string{}}
		if ref, ok := branch.SingleRef(); ok {
			key, found := schemaDefinitionKeyForRef(ref, bundle, names)
			if !found {
				return mixedUnion{}, false, nil
			}
			definition, _ := bundle.Definition(key)
			if !isObjectDefinition(definition) {
				return mixedUnion{}, false, nil
			}
			variant.schema = definition
			variant.inline = false
			variant.typeName = typeNameForRef(ref, names)
		} else {
			for _, wireName := range sortedSchemaPropertyNames(branch.Properties) {
				literal := branch.Properties[wireName].Const
				if len(literal) == 0 {
					continue
				}
				var compact bytes.Buffer
				if err := json.Compact(&compact, literal); err != nil {
					return mixedUnion{}, false, fmt.Errorf("%s branch %d property %q: invalid const: %w", name, index, wireName, err)
				}
				variant.constFields[wireName] = compact.String()
			}
			_, hasTagged := taggedObjectUnion(branch)
			_, hasUntagged := untaggedObjectUnion(branch, hasTagged)
			_, hasStringObject := mixedStringObjectUnionValues(branch)
			variant.rawFallback = hasTagged || hasUntagged || hasStringObject
		}
		union.variants = append(union.variants, variant)
	}

	defined := make([]map[string]bool, len(union.variants))
	for index, variant := range union.variants {
		defined[index] = definedObjectKeys(variant.schema)
	}
	for index := range union.variants {
		for _, key := range sortedStrings(union.variants[index].schema.Required) {
			unique := true
			for other := range union.variants {
				if other != index && defined[other][key] {
					unique = false
					break
				}
			}
			if unique {
				union.variants[index].selectors = append(union.variants[index].selectors, key)
			}
		}
	}

	definitionNames := map[string]bool{}
	for _, definitionName := range names {
		definitionNames[definitionName] = true
	}
	labels := map[string]bool{}
	for index := range union.variants {
		variant := &union.variants[index]
		switch {
		case len(variant.selectors) > 0:
			variant.label = goFieldName(variant.selectors[0])
		case !variant.inline:
			variant.label = variant.typeName
		case mixedUnionVariantLabels[name][index] != "":
			variant.label = mixedUnionVariantLabels[name][index]
		default:
			variant.label = fmt.Sprintf("Variant%d", index)
		}
		switch variant.label {
		case "RawJSON", "MarshalJSON", "UnmarshalJSON":
			return mixedUnion{}, false, fmt.Errorf("%s variant label %q collides with a union member", name, variant.label)
		}
		if labels[variant.label] {
			return mixedUnion{}, false, fmt.Errorf("%s has two variants labeled %q", name, variant.label)
		}
		labels[variant.label] = true
		if variant.inline {
			variant.typeName = name + variant.label
			if definitionNames[variant.typeName] {
				return mixedUnion{}, false, fmt.Errorf("%s inline variant type %s collides with a schema definition", name, variant.typeName)
			}
		}
		variant.fieldName = unexportedGoFieldName(variant.label)
		if token.IsKeyword(variant.fieldName) {
			variant.fieldName += "Value"
		}
	}

	for index := range union.variants {
		variant := &union.variants[index]
		if len(variant.selectors) > 0 {
			continue
		}
		tagged, ok := taggedObjectUnion(variant.schema)
		if !ok {
			continue
		}
		laterTags := map[string]bool{}
		for _, later := range union.variants[index+1:] {
			if len(later.selectors) > 0 {
				continue
			}
			laterTagged, ok := taggedObjectUnion(later.schema)
			if !ok || laterTagged.Discriminator != tagged.Discriminator {
				continue
			}
			for _, laterVariant := range laterTagged.Variants {
				laterTags[laterVariant.Tag] = true
			}
		}
		if len(laterTags) == 0 {
			continue
		}
		variant.discriminator = tagged.Discriminator
		fieldTypes := structFieldGoTypes(variant.schema, names, bundle)
		for _, branch := range variant.schema.OneOf {
			tags, ok := stringEnumValues(branch.Properties[tagged.Discriminator])
			if !ok || len(tags) != 1 || !laterTags[tags[0]] {
				continue
			}
			properties := map[string]Schema{}
			for _, alternative := range branch.AnyOf {
				for propertyName, property := range alternative.Properties {
					properties[propertyName] = property
				}
			}
			for propertyName, property := range branch.Properties {
				properties[propertyName] = property
			}
			for _, propertyName := range sortedSchemaPropertyNames(properties) {
				if fieldTypes[propertyName] != "json.RawMessage" {
					continue
				}
				goType := goTypeForSchema(properties[propertyName], names, nil, true)
				if goType == "json.RawMessage" {
					continue
				}
				variant.probes = append(variant.probes, mixedUnionProbe{tag: tags[0], field: propertyName, goType: goType})
			}
		}
	}
	return union, true, nil
}

// definedObjectKeys lists the keys an object schema can carry: its properties and those of
// its oneOf branches and anyOf alternatives.
func definedObjectKeys(schema Schema) map[string]bool {
	keys := map[string]bool{}
	var add func(Schema)
	add = func(object Schema) {
		for propertyName := range object.Properties {
			keys[propertyName] = true
		}
		for _, alternative := range object.AnyOf {
			add(alternative)
		}
		for _, branch := range object.OneOf {
			add(branch)
		}
	}
	add(schema)
	return keys
}

// structFieldGoTypes returns the field types renderStruct gives an object schema.
func structFieldGoTypes(schema Schema, names map[string]string, bundle *SchemaBundle) map[string]string {
	properties, required := collectStructProperties(schema)
	out := make(map[string]string, len(properties))
	for propertyName, schemas := range properties {
		out[propertyName] = goTypeForUnionField(schemas, names, required[propertyName], bundle)
	}
	return out
}

func sortedSchemaPropertyNames(properties map[string]Schema) []string {
	out := make([]string, 0, len(properties))
	for propertyName := range properties {
		out = append(out, propertyName)
	}
	sort.Strings(out)
	return out
}

func renderMixedUnionType(union mixedUnion) string {
	name := union.name
	var b strings.Builder
	b.WriteString(fmt.Sprintf("type %s struct {\n", name))
	for _, variant := range union.variants {
		b.WriteString(fmt.Sprintf("\t%s *%s\n", variant.fieldName, variant.typeName))
	}
	b.WriteString("\tRawJSON json.RawMessage\n")
	b.WriteString("}\n\n")
	for _, variant := range union.variants {
		b.WriteString(fmt.Sprintf("func New%s%s(value %s) %s {\n", name, variant.label, variant.typeName, name))
		b.WriteString(fmt.Sprintf("\treturn %s{%s: &value}\n", name, variant.fieldName))
		b.WriteString("}\n\n")
		b.WriteString(fmt.Sprintf("func (v %s) %s() (%s, bool) {\n", name, variant.label, variant.typeName))
		b.WriteString(fmt.Sprintf("\tif v.%s == nil { return %s{}, false }\n", variant.fieldName, variant.typeName))
		b.WriteString(fmt.Sprintf("\treturn *v.%s, true\n", variant.fieldName))
		b.WriteString("}\n\n")
	}
	b.WriteString(renderMixedUnionMarshal(union))
	b.WriteByte('\n')
	b.WriteString(renderMixedUnionUnmarshal(union))
	return b.String()
}

func renderMixedUnionMarshal(union mixedUnion) string {
	name := union.name
	var b strings.Builder
	b.WriteString(fmt.Sprintf("func (v %s) MarshalJSON() ([]byte, error) {\n", name))
	b.WriteString("\tswitch {\n")
	for _, variant := range union.variants {
		b.WriteString(fmt.Sprintf("\tcase v.%s != nil:\n", variant.fieldName))
		if len(variant.constFields) == 0 {
			b.WriteString(fmt.Sprintf("\t\treturn json.Marshal(v.%s)\n", variant.fieldName))
			continue
		}
		b.WriteString(fmt.Sprintf("\t\tdata, err := json.Marshal(v.%s)\n", variant.fieldName))
		b.WriteString("\t\tif err != nil { return nil, err }\n")
		b.WriteString("\t\tvar fields map[string]json.RawMessage\n")
		b.WriteString("\t\tif err := json.Unmarshal(data, &fields); err != nil { return nil, err }\n")
		for _, wireName := range sortedMapKeys(variant.constFields) {
			literal := variant.constFields[wireName]
			b.WriteString(fmt.Sprintf("\t\tif !bytes.Equal(bytes.TrimSpace(fields[%q]), []byte(%q)) { return nil, DecodeError{Field: %q, Reason: %q} }\n", wireName, literal, wireName, "must be "+literal))
		}
		b.WriteString("\t\treturn data, nil\n")
	}
	b.WriteString("\tcase len(bytes.TrimSpace(v.RawJSON)) > 0:\n")
	b.WriteString(fmt.Sprintf("\t\tif !json.Valid(v.RawJSON) { return nil, fmt.Errorf(\"invalid %s raw fallback\") }\n", name))
	b.WriteString("\t\treturn append([]byte(nil), v.RawJSON...), nil\n")
	b.WriteString(fmt.Sprintf("\tdefault:\n\t\treturn nil, DecodeError{Field: \"\", Reason: \"empty %s\"}\n\t}\n", name))
	b.WriteString("}\n")
	return b.String()
}

func renderMixedUnionUnmarshal(union mixedUnion) string {
	name := union.name
	var b strings.Builder
	b.WriteString(fmt.Sprintf("func (v *%s) UnmarshalJSON(data []byte) error {\n", name))
	b.WriteString("\ttrimmed := bytes.TrimSpace(data)\n")
	b.WriteString("\tif bytes.Equal(trimmed, []byte(\"null\")) { return DecodeError{Field: \"\", Reason: \"cannot be null\"} }\n")
	b.WriteString("\tvar raw map[string]json.RawMessage\n")
	b.WriteString("\tif err := json.Unmarshal(data, &raw); err != nil { return err }\n")

	var selected []mixedUnionVariant
	for _, variant := range union.variants {
		if len(variant.selectors) > 0 {
			selected = append(selected, variant)
		}
	}
	if union.exclusive && len(selected) > 1 {
		b.WriteString("\tselected := 0\n")
		for _, variant := range selected {
			b.WriteString(fmt.Sprintf("\tif %s { selected++ }\n", mixedUnionSelectorCondition(variant.selectors)))
		}
		b.WriteString(fmt.Sprintf("\tif selected > 1 { return DecodeError{Field: \"\", Reason: \"matches multiple %s variants\"} }\n", name))
	}
	for _, variant := range selected {
		b.WriteString(fmt.Sprintf("\tif %s {\n", mixedUnionSelectorCondition(variant.selectors)))
		b.WriteString(fmt.Sprintf("\t\tvar value %s\n", variant.typeName))
		b.WriteString("\t\tif err := json.Unmarshal(data, &value); err != nil { return err }\n")
		for _, wireName := range sortedMapKeys(variant.constFields) {
			literal := variant.constFields[wireName]
			b.WriteString(fmt.Sprintf("\t\tif !bytes.Equal(bytes.TrimSpace(raw[%q]), []byte(%q)) { return DecodeError{Field: %q, Reason: %q} }\n", wireName, literal, wireName, "must be "+literal))
		}
		b.WriteString(fmt.Sprintf("\t\t*v = %s{%s: &value}\n", name, variant.fieldName))
		b.WriteString("\t\treturn nil\n")
		b.WriteString("\t}\n")
	}

	discriminators := map[string]string{}
	for _, variant := range union.variants {
		if len(variant.probes) > 0 {
			discriminators[variant.discriminator] = "unionTag" + strings.ToUpper(variant.discriminator[:1]) + variant.discriminator[1:]
		}
	}
	for _, discriminator := range sortedMapKeys(discriminators) {
		tagVariable := discriminators[discriminator]
		b.WriteString(fmt.Sprintf("\tvar %s string\n", tagVariable))
		b.WriteString(fmt.Sprintf("\tif rawTag, ok := raw[%q]; ok { _ = json.Unmarshal(rawTag, &%s) }\n", discriminator, tagVariable))
	}
	for _, variant := range union.variants {
		if len(variant.selectors) > 0 {
			continue
		}
		b.WriteString(fmt.Sprintf("\t{\n\t\tvar value %s\n", variant.typeName))
		b.WriteString("\t\tmatched := json.Unmarshal(data, &value) == nil\n")
		if variant.inline && variant.rawFallback {
			b.WriteString("\t\tmatched = matched && len(value.RawJSON) == 0\n")
		}
		for _, wireName := range sortedMapKeys(variant.constFields) {
			b.WriteString(fmt.Sprintf("\t\tmatched = matched && bytes.Equal(bytes.TrimSpace(raw[%q]), []byte(%q))\n", wireName, variant.constFields[wireName]))
		}
		if len(variant.probes) > 0 {
			b.WriteString("\t\tif matched {\n")
			b.WriteString(fmt.Sprintf("\t\t\tswitch %s {\n", discriminators[variant.discriminator]))
			for _, group := range groupMixedUnionProbes(variant.probes) {
				b.WriteString(fmt.Sprintf("\t\t\tcase %q:\n", group[0].tag))
				for _, probe := range group {
					b.WriteString(fmt.Sprintf("\t\t\t\tif rawField, ok := raw[%q]; ok && !bytes.Equal(bytes.TrimSpace(rawField), []byte(\"null\")) {\n", probe.field))
					b.WriteString(fmt.Sprintf("\t\t\t\t\tvar probe %s\n", probe.goType))
					b.WriteString("\t\t\t\t\tif json.Unmarshal(rawField, &probe) != nil { matched = false }\n")
					b.WriteString("\t\t\t\t}\n")
				}
			}
			b.WriteString("\t\t\t}\n")
			b.WriteString("\t\t}\n")
		}
		b.WriteString("\t\tif matched {\n")
		b.WriteString(fmt.Sprintf("\t\t\t*v = %s{%s: &value}\n", name, variant.fieldName))
		b.WriteString("\t\t\treturn nil\n")
		b.WriteString("\t\t}\n")
		b.WriteString("\t}\n")
	}
	b.WriteString(fmt.Sprintf("\t*v = %s{RawJSON: append([]byte(nil), trimmed...)}\n", name))
	b.WriteString("\treturn nil\n")
	b.WriteString("}\n")
	return b.String()
}

func mixedUnionSelectorCondition(selectors []string) string {
	checks := make([]string, 0, len(selectors))
	for _, selector := range selectors {
		checks = append(checks, fmt.Sprintf("raw[%q] != nil", selector))
	}
	return strings.Join(checks, " || ")
}

// groupMixedUnionProbes groups consecutive probes by tag, keeping their order.
func groupMixedUnionProbes(probes []mixedUnionProbe) [][]mixedUnionProbe {
	var groups [][]mixedUnionProbe
	for _, probe := range probes {
		if len(groups) > 0 && groups[len(groups)-1][0].tag == probe.tag {
			groups[len(groups)-1] = append(groups[len(groups)-1], probe)
			continue
		}
		groups = append(groups, []mixedUnionProbe{probe})
	}
	return groups
}
