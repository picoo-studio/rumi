package builtin

import (
	"encoding/json"
	"reflect"
	"testing"
)

func TestBuildToolFunctions(t *testing.T) {
	tool := NewBuildTool(nil)
	functions, err := tool.Functions()
	if err != nil {
		t.Fatal(err)
	}
	if len(functions) != 1 {
		t.Fatalf("got %d functions, want 1", len(functions))
	}
	function := functions[0]
	if tool.NameSpace()+"_"+function.Name != "build_build" {
		t.Fatalf("unexpected build action: %s_%s", tool.NameSpace(), function.Name)
	}
	if function.Description == "" || !function.SideEffect {
		t.Fatal("build must have a description and be marked as side-effecting")
	}

	data, err := json.Marshal(function.InputSchema)
	if err != nil {
		t.Fatal(err)
	}
	var schema struct {
		Type       string `json:"type"`
		Properties map[string]struct {
			Type string `json:"type"`
		} `json:"properties"`
		Required             []string `json:"required"`
		AdditionalProperties bool     `json:"additionalProperties"`
	}
	if err := json.Unmarshal(data, &schema); err != nil {
		t.Fatal(err)
	}
	if schema.Type != "object" || schema.AdditionalProperties {
		t.Fatalf("unexpected input schema: %s", data)
	}
	if !reflect.DeepEqual(schema.Required, []string{"sourcePath", "productPath"}) {
		t.Fatalf("unexpected required parameters: %v", schema.Required)
	}
	if len(schema.Properties) != 2 {
		t.Fatalf("unexpected properties: %v", schema.Properties)
	}
	for _, name := range schema.Required {
		if schema.Properties[name].Type != "string" {
			t.Fatalf("%s must be a string", name)
		}
	}

	var params BuildParams
	if err := json.Unmarshal([]byte(`{"sourcePath":"/source","productPath":"/output/app.apk"}`), &params); err != nil {
		t.Fatal(err)
	}
	if params.SourcePath != "/source" || params.ProductPath != "/output/app.apk" {
		t.Fatalf("schema parameters did not decode correctly: %+v", params)
	}
}
