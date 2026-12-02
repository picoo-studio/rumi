package core

import (
	"encoding/json"
	"sort"

	"github.com/google/jsonschema-go/jsonschema"
)

// Only decode top-level JSON containers when the declared type excludes strings.
// Scalar coercion, unknown-field removal and semantic value changes are forbidden.
func decodeContainerArguments(value any, schema *jsonschema.Schema) []string {
	object, ok := value.(map[string]any)
	if !ok || schema == nil {
		return nil
	}
	var corrected []string
	for name, field := range schema.Properties {
		text, ok := object[name].(string)
		if !ok || field == nil || field.Ref != "" || len(field.AnyOf) > 0 || len(field.OneOf) > 0 || len(field.AllOf) > 0 {
			continue
		}
		types := append([]string(nil), field.Types...)
		if field.Type != "" {
			types = append(types, field.Type)
		}
		array, record, unambiguous := false, false, len(types) > 0
		for _, kind := range types {
			switch kind {
			case "array":
				array = true
			case "object":
				record = true
			case "null":
			default:
				unambiguous = false
			}
		}
		if !unambiguous {
			continue
		}
		var decoded any
		if json.Unmarshal([]byte(text), &decoded) != nil {
			continue
		}
		switch decoded.(type) {
		case []any:
			if !array {
				continue
			}
		case map[string]any:
			if !record {
				continue
			}
		default:
			continue
		}
		object[name] = decoded
		corrected = append(corrected, name)
	}
	sort.Strings(corrected)
	return corrected
}
