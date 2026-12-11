package protocol

import (
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"
)

func TestAskForApprovalPreservesStringAndGranularVariants(t *testing.T) {
	for _, want := range []AskForApproval{
		AskForApprovalUntrusted,
		AskForApprovalOnRequest,
		AskForApprovalNever,
	} {
		encoded, err := json.Marshal(want)
		if err != nil {
			t.Fatal(err)
		}
		var decoded AskForApproval
		if err := json.Unmarshal(encoded, &decoded); err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(decoded, want) {
			t.Fatalf("decoded approval = %#v, want %#v", decoded, want)
		}
	}

	granularJSON := []byte(`{"granular":{"mcp_elicitations":true,"rules":false,"sandbox_approval":true}}`)
	var granular AskForApproval
	if err := json.Unmarshal(granularJSON, &granular); err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(granular)
	if err != nil {
		t.Fatal(err)
	}
	var gotObject map[string]any
	var wantObject map[string]any
	if err := json.Unmarshal(encoded, &gotObject); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(granularJSON, &wantObject); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(gotObject, wantObject) {
		t.Fatalf("granular approval = %#v, want %#v", gotObject, wantObject)
	}
}

func TestGeneratedStructUsesSerdeAliasesAndOmitsUnsetOptionals(t *testing.T) {
	var screenshot AppScreenshot
	if err := json.Unmarshal([]byte(`{"file_id":"file-1","user_prompt":"look"}`), &screenshot); err != nil {
		t.Fatal(err)
	}
	fileID, ok := screenshot.FileID.Value()
	if !ok || fileID != "file-1" {
		t.Fatalf("FileID = %q, %v; want file-1, true", fileID, ok)
	}
	if screenshot.UserPrompt != "look" {
		t.Fatalf("UserPrompt = %q, want look", screenshot.UserPrompt)
	}

	encoded, err := json.Marshal(AppScreenshot{UserPrompt: "look"})
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(encoded), "fileId") {
		t.Fatalf("encoded unset optional field: %s", encoded)
	}
}

func TestGeneratedStructRejectsMissingRequiredField(t *testing.T) {
	var screenshot AppScreenshot
	err := json.Unmarshal([]byte(`{"fileId":"file-1"}`), &screenshot)
	if err == nil || !strings.Contains(err.Error(), "userPrompt") {
		t.Fatalf("err = %v, want missing userPrompt error", err)
	}
	var decodeErr DecodeError
	if !errors.As(err, &decodeErr) || decodeErr.Field != "userPrompt" {
		t.Fatalf("err = %v, want DecodeError for userPrompt", err)
	}
}

func TestClientRequestAllowsMissingOptionalParams(t *testing.T) {
	params, ok, err := (ClientRequest{Method: "account/rateLimits/read"}).AccountRateLimitsReadParams()
	if !ok || err != nil || params.IsSet() {
		t.Fatalf("params = %#v, ok = %v, err = %v; want unset, true, nil", params, ok, err)
	}
}

func TestGeneratedTaggedUnionUsesVariantAliases(t *testing.T) {
	var path FileSystemSpecialPath
	if err := json.Unmarshal([]byte(`{"kind":"current_working_directory"}`), &path); err != nil {
		t.Fatal(err)
	}
	if path.Kind != "project_roots" {
		t.Fatalf("Kind = %q, want project_roots", path.Kind)
	}
}

func TestGeneratedTaggedUnionPreservesUnknownDiscriminator(t *testing.T) {
	var path FileSystemSpecialPath
	if err := json.Unmarshal([]byte(`{"kind":"future_path","path":{"nested":true}}`), &path); err != nil {
		t.Fatal(err)
	}
	if path.Kind != "future_path" {
		t.Fatalf("Kind = %q, want future_path", path.Kind)
	}
	if string(path.RawJSON) != `{"kind":"future_path","path":{"nested":true}}` {
		t.Fatalf("RawJSON = %s, want original payload", path.RawJSON)
	}
	encoded, err := json.Marshal(path)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `{"kind":"future_path","path":{"nested":true}}` {
		t.Fatalf("encoded = %s, want original payload", encoded)
	}
}

func TestGeneratedImageInputSupportsURLAndFileIDAlternatives(t *testing.T) {
	tests := []struct {
		name      string
		json      string
		roundtrip string
		initial   string
	}{
		{name: "url", json: `{"type":"image","url":"data:image/png;base64,AA=="}`},
		{name: "file id", json: `{"type":"image","fileId":"file-1"}`},
		{name: "both accepted", json: `{"type":"image","url":"data:image/png;base64,AA==","fileId":"file-1"}`},
		{name: "file id ignores invalid url", json: `{"type":"image","url":1,"fileId":"file-1"}`, roundtrip: `{"type":"image","fileId":"file-1"}`},
		{name: "url ignores invalid file id", json: `{"type":"image","url":"data:image/png;base64,AA==","fileId":{}}`, roundtrip: `{"type":"image","url":"data:image/png;base64,AA=="}`},
		{name: "file id clears stale invalid url", initial: `{"type":"image","url":"old"}`, json: `{"type":"image","url":1,"fileId":"file-1"}`, roundtrip: `{"type":"image","fileId":"file-1"}`},
		{name: "file id clears stale absent url", initial: `{"type":"image","url":"old"}`, json: `{"type":"image","fileId":"file-1"}`},
		{name: "url clears stale file id", initial: `{"type":"image","fileId":"old"}`, json: `{"type":"image","url":"data:image/png;base64,AA==","fileId":{}}`, roundtrip: `{"type":"image","url":"data:image/png;base64,AA=="}`},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var input UserInput
			if tt.initial != "" {
				if err := json.Unmarshal([]byte(tt.initial), &input); err != nil {
					t.Fatal(err)
				}
			}
			if err := json.Unmarshal([]byte(tt.json), &input); err != nil {
				t.Fatal(err)
			}
			encoded, err := json.Marshal(input)
			if err != nil {
				t.Fatal(err)
			}
			wantJSON := tt.roundtrip
			if wantJSON == "" {
				wantJSON = tt.json
			}
			var got, want map[string]any
			if err := json.Unmarshal(encoded, &got); err != nil {
				t.Fatal(err)
			}
			if err := json.Unmarshal([]byte(wantJSON), &want); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(got, want) {
				t.Fatalf("roundtrip = %s, want %s", encoded, wantJSON)
			}
		})
	}

	for _, invalid := range []string{
		`{"type":"image"}`,
		`{"type":"image","url":1}`,
		`{"type":"image","fileId":{}}`,
		`{"type":"image","url":1,"fileId":{}}`,
	} {
		for _, input := range []UserInput{{}, {URL: SomeNonNull("old"), FileID: SomeNonNull("old")}} {
			var decodeErr DecodeError
			if err := json.Unmarshal([]byte(invalid), &input); !errors.As(err, &decodeErr) {
				t.Errorf("input = %s: err = %v, want DecodeError", invalid, err)
			}
		}
	}

	var input UserInput
	if err := json.Unmarshal([]byte(`{"type":"audio","url":1}`), &input); err == nil {
		t.Fatal("audio input accepted a non-string URL")
	}
}

func TestGeneratedTaggedUnionRequiresVariantFields(t *testing.T) {
	var tool DynamicToolSpec
	err := json.Unmarshal([]byte(`{"type":"function"}`), &tool)
	var decodeErr DecodeError
	if !errors.As(err, &decodeErr) || !isOneOf(decodeErr.Field, "description", "inputSchema", "name") {
		t.Fatalf("err = %v, want DecodeError for a missing function variant field", err)
	}
}

func TestThreadItemAgentMessageDoesNotRequireSubAgentKind(t *testing.T) {
	var item ThreadItem
	if err := json.Unmarshal([]byte(`{"type":"agentMessage","id":"item-1","text":"ok","phase":"final_answer","memoryCitation":null}`), &item); err != nil {
		t.Fatal(err)
	}
	if item.TypeValue != "agentMessage" {
		t.Fatalf("type = %q, want agentMessage", item.TypeValue)
	}
	if text, ok := item.Text.Value(); !ok || text != "ok" {
		t.Fatalf("text = %q, %t, want ok, true", text, ok)
	}
}

func TestGeneratedCommandActionAcceptsVariantPathShapes(t *testing.T) {
	tests := []struct {
		name   string
		action string
	}{
		{
			name:   "read path",
			action: `{"type":"read","command":"cat notes.txt","name":"notes.txt","path":"/tmp/notes.txt"}`,
		},
		{
			name:   "search nullable path",
			action: `{"type":"search","command":"rg needle","path":null,"query":"needle"}`,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			params := `{"item":{"type":"commandExecution","id":"item-1","command":"command","commandActions":[` + tt.action + `],"cwd":"/tmp","status":"inProgress"},"startedAtMs":1,"threadId":"thread-1","turnId":"turn-1"}`
			decoded, err := DecodeServerNotificationPayload("item/started", json.RawMessage(params))
			if err != nil {
				t.Fatal(err)
			}
			notification, ok := decoded.(ItemStartedNotification)
			if !ok {
				t.Fatalf("payload = %T, want ItemStartedNotification", decoded)
			}
			actions, ok := notification.Item.CommandActions.Value()
			if !ok || len(actions) != 1 {
				t.Fatalf("command actions = %#v, %t, want one action", actions, ok)
			}
			encoded, err := json.Marshal(actions[0])
			if err != nil {
				t.Fatal(err)
			}
			assertJSONEqual(t, encoded, tt.action)
		})
	}

	var read CommandAction
	err := json.Unmarshal([]byte(`{"type":"read","command":"cat notes.txt","name":"notes.txt","path":null}`), &read)
	var decodeErr DecodeError
	if !errors.As(err, &decodeErr) || decodeErr.Field != "path" {
		t.Fatalf("err = %v, want DecodeError for null read path", err)
	}
}

func TestGeneratedResponseItemAcceptsVariantArgumentShapes(t *testing.T) {
	tests := []struct {
		name string
		json string
	}{
		{
			name: "function call string arguments",
			json: `{"type":"function_call","arguments":"{\"query\":\"docs\"}","call_id":"call-1","name":"search"}`,
		},
		{
			name: "tool search object arguments",
			json: `{"type":"tool_search_call","arguments":{"query":"docs"},"execution":"exec-1"}`,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var item ResponseItem
			if err := json.Unmarshal([]byte(tt.json), &item); err != nil {
				t.Fatal(err)
			}
			encoded, err := json.Marshal(item)
			if err != nil {
				t.Fatal(err)
			}
			assertJSONEqual(t, encoded, tt.json)
		})
	}
}

func TestGeneratedRawMessageAliasDecodesResourceContent(t *testing.T) {
	payload := `{"uri":"file:///example.txt","mimeType":"text/plain","text":"hello"}`
	var content ResourceContent
	if err := json.Unmarshal([]byte(payload), &content); err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(content)
	if err != nil {
		t.Fatal(err)
	}
	assertJSONEqual(t, encoded, payload)
}

func TestGeneratedNullableNamedParamsPreserveJSONMethods(t *testing.T) {
	payload := `{"ephemeral":true}`
	var params NullableRemoteControlEnableParams
	if err := json.Unmarshal([]byte(payload), &params); err != nil {
		t.Fatal(err)
	}
	value, ok := Optional[RemoteControlEnableParams](params).Value()
	if !ok || value.Ephemeral != SomeNonNull(true) {
		t.Fatalf("params = %#v, want non-null ephemeral params", params)
	}
	encoded, err := json.Marshal(params)
	if err != nil {
		t.Fatal(err)
	}
	assertJSONEqual(t, encoded, payload)
}

func TestGeneratedAccountHonorsVariantRequiredNullability(t *testing.T) {
	payload := `{"type":"chatgpt","email":null,"planType":"plus"}`
	var account Account
	if err := json.Unmarshal([]byte(payload), &account); err != nil {
		t.Fatal(err)
	}
	if !account.Email.IsNull() {
		t.Fatalf("email = %#v, want explicit null", account.Email)
	}
	encoded, err := json.Marshal(account)
	if err != nil {
		t.Fatal(err)
	}
	assertJSONEqual(t, encoded, payload)

	var missingEmail Account
	err = json.Unmarshal([]byte(`{"type":"chatgpt","planType":"plus"}`), &missingEmail)
	var decodeErr DecodeError
	if !errors.As(err, &decodeErr) || decodeErr.Field != "email" {
		t.Fatalf("err = %v, want DecodeError for missing email", err)
	}

	var nullPlanType Account
	err = json.Unmarshal([]byte(`{"type":"chatgpt","email":null,"planType":null}`), &nullPlanType)
	if err == nil || !strings.Contains(err.Error(), "field planType") {
		t.Fatalf("err = %v, want null rejection for planType", err)
	}
}

func TestThreadTimelineEntryUsesCanonicalCamelCaseWireNames(t *testing.T) {
	tests := []struct {
		name        string
		json        string
		startedAt   int64
		completedAt int64
		durationMs  int64
	}{
		{
			name: "item",
			json: `{"type":"item","item":{"type":"agentMessage","id":"item-1","text":"ok","phase":"final_answer"},"position":1,"turnId":"turn-1"}`,
		},
		{
			name:      "turn started",
			json:      `{"type":"turnStarted","position":2,"turnId":"turn-1","startedAt":10}`,
			startedAt: 10,
		},
		{
			name:      "turn completed",
			json:      `{"type":"turnCompleted","position":3,"turnId":"turn-1","status":"completed","error":null,"startedAt":10,"completedAt":20,"durationMs":10}`,
			startedAt: 10, completedAt: 20, durationMs: 10,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var entry ThreadTimelineEntry
			if err := json.Unmarshal([]byte(tt.json), &entry); err != nil {
				t.Fatal(err)
			}
			if turnID, ok := entry.TurnID.Value(); !ok || turnID != "turn-1" {
				t.Fatalf("turn ID = %q, %t", turnID, ok)
			}
			if tt.startedAt != 0 {
				if startedAt, ok := entry.StartedAt.Value(); !ok || startedAt != tt.startedAt {
					t.Fatalf("startedAt = %d, %t", startedAt, ok)
				}
			}
			if tt.completedAt != 0 {
				if completedAt, ok := entry.CompletedAt.Value(); !ok || completedAt != tt.completedAt {
					t.Fatalf("completedAt = %d, %t", completedAt, ok)
				}
			}
			if tt.durationMs != 0 {
				if durationMs, ok := entry.DurationMs.Value(); !ok || durationMs != tt.durationMs {
					t.Fatalf("durationMs = %d, %t", durationMs, ok)
				}
			}
			encoded, err := json.Marshal(entry)
			if err != nil {
				t.Fatal(err)
			}
			assertJSONEqual(t, encoded, tt.json)
		})
	}
}

func TestGeneratedTaggedUnionMarshalRejectsInvalidVariant(t *testing.T) {
	_, err := json.Marshal(DynamicToolSpec{TypeValue: "function"})
	var decodeErr DecodeError
	if !errors.As(err, &decodeErr) || !isOneOf(decodeErr.Field, "description", "inputSchema", "name") {
		t.Fatalf("err = %v, want DecodeError for a missing function variant field", err)
	}

	_, err = json.Marshal(DynamicToolSpec{TypeValue: "future"})
	if !errors.As(err, &decodeErr) || decodeErr.Field != "type" {
		t.Fatalf("err = %v, want DecodeError for unsupported type", err)
	}
}

func TestGeneratedUntaggedObjectUnionPreservesUnknownVariant(t *testing.T) {
	payload := []byte(`{"serverName":"server-1","threadId":"thread-1","mode":"future","message":"Try this","future":{"nested":true}}`)
	var unknown McpServerElicitationRequestParams
	if err := json.Unmarshal(payload, &unknown); err != nil {
		t.Fatal(err)
	}
	if string(unknown.RawJSON) != string(payload) {
		t.Fatalf("RawJSON = %s, want original payload", unknown.RawJSON)
	}
	encoded, err := json.Marshal(unknown)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != string(payload) {
		t.Fatalf("encoded = %s, want original payload", encoded)
	}

	var invalidKnownVariant McpServerElicitationRequestParams
	err = json.Unmarshal([]byte(`{"serverName":"server-1","threadId":"thread-1","mode":"form","message":"Fill this in"}`), &invalidKnownVariant)
	var decodeErr DecodeError
	if !errors.As(err, &decodeErr) || !strings.Contains(decodeErr.Reason, "oneOf") {
		t.Fatalf("err = %v, want oneOf variant mismatch for malformed known variant", err)
	}

	var form McpServerElicitationRequestParams
	if err := json.Unmarshal([]byte(`{
		"serverName":"server-1",
		"threadId":"thread-1",
		"mode":"form",
		"message":"Fill this in",
		"requestedSchema":{"properties":{},"type":"object"}
	}`), &form); err != nil {
		t.Fatal(err)
	}
	mode, ok := form.Mode.Value()
	if !ok || mode != "form" {
		t.Fatalf("Mode = %q, %v; want form, true", mode, ok)
	}

	openAIFormPayload := `{"serverName":"server-1","threadId":"thread-1","mode":"openai/form","message":"Fill this in","requestedSchema":null}`
	var openAIForm McpServerElicitationRequestParams
	if err := json.Unmarshal([]byte(openAIFormPayload), &openAIForm); err != nil {
		t.Fatal(err)
	}
	encoded, err = json.Marshal(openAIForm)
	if err != nil {
		t.Fatal(err)
	}
	assertJSONEqual(t, encoded, openAIFormPayload)
}

func TestGeneratedCodexErrorInfoPreservesOpenVariants(t *testing.T) {
	for _, payload := range []string{`"futureError"`, `{"futureError":true}`} {
		var value CodexErrorInfo
		if err := json.Unmarshal([]byte(payload), &value); err != nil {
			t.Fatal(err)
		}
		encoded, err := json.Marshal(value)
		if err != nil {
			t.Fatal(err)
		}
		assertJSONEqual(t, encoded, payload)
	}
}

func TestGeneratedMultiAgentModeSupportsBuiltInAndCustomUnion(t *testing.T) {
	encoded, err := json.Marshal(MultiAgentModeProactive)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `"proactive"` {
		t.Fatalf("encoded proactive mode = %s, want proactive string", encoded)
	}

	var explicit MultiAgentMode
	if err := json.Unmarshal([]byte(`"explicitRequestOnly"`), &explicit); err != nil {
		t.Fatal(err)
	}
	if explicit.Mode != "explicitRequestOnly" {
		t.Fatalf("Mode = %q, want explicitRequestOnly", explicit.Mode)
	}

	custom := CustomMultiAgentMode("review-only")
	encoded, err = json.Marshal(custom)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `{"custom":"review-only"}` {
		t.Fatalf("encoded custom mode = %s, want custom object", encoded)
	}

	var decodedCustom MultiAgentMode
	if err := json.Unmarshal([]byte(`{"custom":"review-only"}`), &decodedCustom); err != nil {
		t.Fatal(err)
	}
	customValue, ok := decodedCustom.Custom.Value()
	if !ok || customValue != "review-only" {
		t.Fatalf("Custom = %q, %v; want review-only, true", customValue, ok)
	}

	var future MultiAgentMode
	if err := json.Unmarshal([]byte(`"futureMode"`), &future); err != nil {
		t.Fatal(err)
	}
	encoded, err = json.Marshal(future)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `"futureMode"` {
		t.Fatalf("encoded future mode = %s, want raw string", encoded)
	}
}

func TestGeneratedObjectStructRejectsTopLevelNull(t *testing.T) {
	var empty AttestationGenerateParams
	err := json.Unmarshal([]byte(`null`), &empty)
	if err == nil || !strings.Contains(err.Error(), "cannot be null") {
		t.Fatalf("err = %v, want null object rejection", err)
	}

	var optionalOnly AppsListParams
	err = json.Unmarshal([]byte(` null `), &optionalOnly)
	if err == nil || !strings.Contains(err.Error(), "cannot be null") {
		t.Fatalf("err = %v, want null object rejection", err)
	}
}

// Option<serde_json::Value> fields have an unconstrained schema, and the
// app-server serializes None as null.
func TestGeneratedUnconstrainedFieldsAcceptNull(t *testing.T) {
	var status ListMcpServerStatusResponse
	payload := `{"data":[{"name":"not-ready","runtimeStatus":null,"pluginId":null,"httpOrigin":null,` +
		`"serverInfo":null,"serverCapabilities":null,"toolListMeta":null,"tools":{},"toolsError":null,` +
		`"resources":[],"resourceTemplates":[],"authStatus":"unknown"}],"nextCursor":null}`
	if err := json.Unmarshal([]byte(payload), &status); err != nil {
		t.Fatalf("mcpServerStatus/list response with null capabilities: %v", err)
	}
	if got := string(status.Data[0].ServerCapabilities); got != "null" {
		t.Fatalf("serverCapabilities = %q, want the null it was sent", got)
	}

	var limits GetAccountRateLimitsResponse
	if err := json.Unmarshal([]byte(`{"rateLimits":{},"rateLimitUpsell":null}`), &limits); err != nil {
		t.Fatalf("account/rateLimits/read response with a null upsell: %v", err)
	}
	encoded, err := json.Marshal(limits)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(encoded), `"rateLimitUpsell":null`) {
		t.Fatalf("re-encoded response lost the null upsell: %s", encoded)
	}

	limits = GetAccountRateLimitsResponse{}
	if err := json.Unmarshal([]byte(`{"rateLimits":{}}`), &limits); err != nil {
		t.Fatal(err)
	}
	if encoded, err = json.Marshal(limits); err != nil {
		t.Fatal(err)
	}
	if limits.RateLimitUpsell != nil || strings.Contains(string(encoded), "rateLimitUpsell") {
		t.Fatalf("absent upsell = %q, encoded as %s; want it absent", limits.RateLimitUpsell, encoded)
	}

	encoded, err = json.Marshal(ThreadApproveGuardianDeniedActionParams{ThreadID: "thread-1", Event: json.RawMessage("null")})
	if err != nil {
		t.Fatalf("required unconstrained field set to null: %v", err)
	}
	if !strings.Contains(string(encoded), `"event":null`) {
		t.Fatalf("encoded params = %s, want a null event", encoded)
	}
}

func TestGeneratedClientNotificationInitializedWireShape(t *testing.T) {
	encoded, err := json.Marshal(NewInitializedNotification())
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `{"method":"initialized"}` {
		t.Fatalf("encoded = %s, want initialized notification", encoded)
	}
}

func TestGeneratedClientNotificationRejectsUnknownMethod(t *testing.T) {
	_, err := json.Marshal(ClientNotification{Method: ClientNotificationMethod("future/missing")})
	if err == nil || !strings.Contains(err.Error(), "unsupported client notification method") {
		t.Fatalf("err = %v, want unsupported client notification method", err)
	}
}

func TestGeneratedStructAppliesSerdeDefaultsOnMissingFields(t *testing.T) {
	var info AppInfo
	if err := json.Unmarshal([]byte(`{"id":"app-1","name":"App One"}`), &info); err != nil {
		t.Fatal(err)
	}
	enabled, ok := info.IsEnabled.Value()
	if !ok || !enabled {
		t.Fatalf("IsEnabled = %v, %v; want default true", enabled, ok)
	}
	pluginDisplayNames, ok := info.PluginDisplayNames.Value()
	if !ok || len(pluginDisplayNames) != 0 {
		t.Fatalf("PluginDisplayNames = %#v, %v; want default empty list", pluginDisplayNames, ok)
	}
}

func TestPluginDetailOnboardingSkillPreservesDefaultNullAndValue(t *testing.T) {
	base := map[string]any{
		"appTemplates":    []any{},
		"apps":            []any{},
		"hooks":           []any{},
		"marketplaceName": "marketplace",
		"mcpServers":      []any{},
		"skills":          []any{},
		"summary": map[string]any{
			"authPolicy":    "ON_USE",
			"enabled":       true,
			"id":            "plugin-1",
			"installPolicy": "AVAILABLE",
			"installed":     true,
			"name":          "Plugin One",
			"source":        map[string]any{"type": "remote"},
		},
	}
	wantSkill := SkillSummary{Name: "setup", Description: "Run setup", Enabled: true}
	tests := []struct {
		name    string
		present bool
		value   any
		want    Optional[SkillSummary]
	}{
		{name: "missing defaults to null", want: Null[SkillSummary]()},
		{name: "explicit null", present: true, want: Null[SkillSummary]()},
		{
			name:    "object",
			present: true,
			value: map[string]any{
				"description": "Run setup",
				"enabled":     true,
				"name":        "setup",
			},
			want: Some(wantSkill),
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			payload := make(map[string]any, len(base)+1)
			for key, value := range base {
				payload[key] = value
			}
			if tt.present {
				payload["onboardingSkill"] = tt.value
			}
			data, err := json.Marshal(payload)
			if err != nil {
				t.Fatal(err)
			}
			var detail PluginDetail
			if err := json.Unmarshal(data, &detail); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(detail.OnboardingSkill, tt.want) {
				t.Fatalf("OnboardingSkill = %#v, want %#v", detail.OnboardingSkill, tt.want)
			}

			encoded, err := json.Marshal(detail)
			if err != nil {
				t.Fatal(err)
			}
			var roundtrip map[string]json.RawMessage
			if err := json.Unmarshal(encoded, &roundtrip); err != nil {
				t.Fatal(err)
			}
			raw, ok := roundtrip["onboardingSkill"]
			if !ok {
				t.Fatalf("encoded = %s, missing onboardingSkill", encoded)
			}
			if tt.want.IsNull() {
				if string(raw) != "null" {
					t.Fatalf("onboardingSkill = %s, want null", raw)
				}
				return
			}
			var skill SkillSummary
			if err := json.Unmarshal(raw, &skill); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(skill, wantSkill) {
				t.Fatalf("onboardingSkill = %#v, want %#v", skill, wantSkill)
			}
		})
	}
}

func TestGeneratedStructPreservesFlattenedAdditionalFields(t *testing.T) {
	var config AnalyticsConfig
	if err := json.Unmarshal([]byte(`{"enabled":true,"customFlag":"kept","nested":{"value":1}}`), &config); err != nil {
		t.Fatal(err)
	}
	enabled, ok := config.Enabled.Value()
	if !ok || !enabled {
		t.Fatalf("Enabled = %v, %v; want true, true", enabled, ok)
	}
	if string(config.Additional["customFlag"]) != `"kept"` {
		t.Fatalf("Additional customFlag = %s, want kept", config.Additional["customFlag"])
	}
	if string(config.Additional["nested"]) != `{"value":1}` {
		t.Fatalf("Additional nested = %s, want nested object", config.Additional["nested"])
	}

	encoded, err := json.Marshal(config)
	if err != nil {
		t.Fatal(err)
	}
	encodedText := string(encoded)
	for _, required := range []string{`"enabled":true`, `"customFlag":"kept"`, `"nested":{"value":1}`} {
		if !strings.Contains(encodedText, required) {
			t.Fatalf("encoded = %s, missing %s", encodedText, required)
		}
	}
}

func TestGeneratedStructHonorsSkipSerializingIfFalse(t *testing.T) {
	params := ProcessSpawnParams{
		Command:       []string{"bash", "-lc", "true"},
		Cwd:           AbsolutePathBuf("/tmp"),
		ProcessHandle: "proc-1",
		StreamStdin:   SomeNonNull(true),
		Tty:           SomeNonNull(false),
	}
	encoded, err := json.Marshal(params)
	if err != nil {
		t.Fatal(err)
	}
	encodedText := string(encoded)
	if strings.Contains(encodedText, `"tty"`) {
		t.Fatalf("encoded skip-serializing false field: %s", encodedText)
	}
	if !strings.Contains(encodedText, `"streamStdin":true`) {
		t.Fatalf("encoded = %s, want streamStdin true", encodedText)
	}

	rateLimits := GetAccountRateLimitsParams{
		ExcludeResetCreditDetails: SomeNonNull(false),
		SupportsLunaReserve:       SomeNonNull(false),
	}
	encoded, err = json.Marshal(rateLimits)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `{}` {
		t.Fatalf("encoded rate-limit defaults = %s, want {}", encoded)
	}
	var decoded GetAccountRateLimitsParams
	if err := json.Unmarshal([]byte(`{}`), &decoded); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(decoded, rateLimits) {
		t.Fatalf("decoded rate-limit defaults = %#v, want %#v", decoded, rateLimits)
	}
}

func TestGeneratedStructHonorsOptionAndVecSkipSerializingIf(t *testing.T) {
	toolCall := McpServerToolCallParams{
		Server:   "server-1",
		ThreadID: "thread-1",
		Tool:     "tool-1",
	}
	encoded, err := json.Marshal(toolCall)
	if err != nil {
		t.Fatal(err)
	}
	encodedText := string(encoded)
	for _, omitted := range []string{`"_meta"`, `"arguments"`} {
		if strings.Contains(encodedText, omitted) {
			t.Fatalf("encoded omitted Option::is_none field %s: %s", omitted, encodedText)
		}
	}

	skills := SkillsListParams{Cwds: SomeNonNull([]string{})}
	encoded, err = json.Marshal(skills)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(encoded), `"cwds"`) {
		t.Fatalf("encoded empty Vec::is_empty field: %s", encoded)
	}

	hooks := HooksListParams{Cwds: SomeNonNull([]string{"/tmp"})}
	encoded, err = json.Marshal(hooks)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(encoded), `"cwds":["/tmp"]`) {
		t.Fatalf("encoded = %s, want non-empty cwds", encoded)
	}
}

func TestGeneratedOpenObjectPreservesAppToolsConfig(t *testing.T) {
	var config AppConfig
	if err := json.Unmarshal([]byte(`{"tools":{"search":{"enabled":true},"shell":{"approval":"never"}}}`), &config); err != nil {
		t.Fatal(err)
	}
	tools, ok := config.Tools.Value()
	if !ok {
		t.Fatal("tools should be present")
	}
	if string(tools["search"]) != `{"enabled":true}` {
		t.Fatalf("search tool = %s, want preserved raw object", tools["search"])
	}
	if string(tools["shell"]) != `{"approval":"never"}` {
		t.Fatalf("shell tool = %s, want preserved raw object", tools["shell"])
	}

	encoded, err := json.Marshal(config)
	if err != nil {
		t.Fatal(err)
	}
	var roundTrip map[string]json.RawMessage
	if err := json.Unmarshal(encoded, &roundTrip); err != nil {
		t.Fatal(err)
	}
	var roundTripTools map[string]json.RawMessage
	if err := json.Unmarshal(roundTrip["tools"], &roundTripTools); err != nil {
		t.Fatal(err)
	}
	if string(roundTripTools["search"]) != `{"enabled":true}` || string(roundTripTools["shell"]) != `{"approval":"never"}` {
		t.Fatalf("round-trip tools = %s", roundTrip["tools"])
	}

	var nullTools AppToolsConfig
	err = json.Unmarshal([]byte(`null`), &nullTools)
	if err == nil || !strings.Contains(err.Error(), "cannot be null") {
		t.Fatalf("err = %v, want null object rejection", err)
	}
}

func TestGeneratedOptionalRawMessagesOmitUnsetFields(t *testing.T) {
	notification := JSONRPCNotification{Method: "initialized"}
	encoded, err := json.Marshal(notification)
	if err != nil {
		t.Fatal(err)
	}
	encodedText := string(encoded)
	if strings.Contains(encodedText, `"params"`) {
		t.Fatalf("encoded unset raw params: %s", encodedText)
	}

	errorObject := JSONRPCErrorError{Code: -32603, Message: "internal"}
	encoded, err = json.Marshal(errorObject)
	if err != nil {
		t.Fatal(err)
	}
	encodedText = string(encoded)
	if strings.Contains(encodedText, `"data"`) {
		t.Fatalf("encoded unset raw data: %s", encodedText)
	}
}

func TestGeneratedDoubleOptionDistinguishesOmittedNullAndValue(t *testing.T) {
	var omitted ProcessSpawnParams
	if err := json.Unmarshal([]byte(`{"command":["bash"],"cwd":"/tmp","processHandle":"proc-1"}`), &omitted); err != nil {
		t.Fatal(err)
	}
	if omitted.OutputBytesCap.IsSet() {
		t.Fatal("omitted outputBytesCap should remain unset")
	}
	encodedOmitted, err := json.Marshal(omitted)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(encodedOmitted), "outputBytesCap") {
		t.Fatalf("encoded omitted double-option field: %s", encodedOmitted)
	}

	var explicitNull ProcessSpawnParams
	if err := json.Unmarshal([]byte(`{"command":["bash"],"cwd":"/tmp","processHandle":"proc-1","outputBytesCap":null}`), &explicitNull); err != nil {
		t.Fatal(err)
	}
	if !explicitNull.OutputBytesCap.IsNull() {
		t.Fatal("explicit null outputBytesCap should be set null")
	}
	encodedNull, err := json.Marshal(explicitNull)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(encodedNull), `"outputBytesCap":null`) {
		t.Fatalf("encoded = %s, want explicit null outputBytesCap", encodedNull)
	}

	var explicitValue ProcessSpawnParams
	if err := json.Unmarshal([]byte(`{"command":["bash"],"cwd":"/tmp","processHandle":"proc-1","outputBytesCap":1024}`), &explicitValue); err != nil {
		t.Fatal(err)
	}
	value, ok := explicitValue.OutputBytesCap.Value()
	if !ok || value != 1024 {
		t.Fatalf("OutputBytesCap = %d, %v; want 1024, true", value, ok)
	}
}

func TestGeneratedUnsignedIntegerFormatsRejectNegativeAndKeepUint64Range(t *testing.T) {
	var negative McpElicitationTitledMultiSelectEnumSchema
	err := json.Unmarshal([]byte(`{"items":{"anyOf":[]},"maxItems":-1,"type":"array"}`), &negative)
	if err == nil || !strings.Contains(err.Error(), "maxItems") {
		t.Fatalf("err = %v, want maxItems negative rejection", err)
	}

	var max McpElicitationTitledMultiSelectEnumSchema
	if err := json.Unmarshal([]byte(`{"items":{"anyOf":[]},"maxItems":18446744073709551615,"type":"array"}`), &max); err != nil {
		t.Fatal(err)
	}
	value, ok := max.MaxItems.Value()
	if !ok || value != ^uint64(0) {
		t.Fatalf("MaxItems = %d, %v; want max uint64, true", value, ok)
	}
}

func TestGeneratedIntegerBoundsRejectSchemaOutOfRangeValues(t *testing.T) {
	var invalid AdditionalFileSystemPermissions
	err := json.Unmarshal([]byte(`{"globScanMaxDepth":0}`), &invalid)
	if err == nil || !strings.Contains(err.Error(), "globScanMaxDepth") {
		t.Fatalf("err = %v, want globScanMaxDepth minimum rejection", err)
	}

	var valid AdditionalFileSystemPermissions
	if err := json.Unmarshal([]byte(`{"globScanMaxDepth":1}`), &valid); err != nil {
		t.Fatal(err)
	}
	value, ok := valid.GlobScanMaxDepth.Value()
	if !ok || value != 1 {
		t.Fatalf("GlobScanMaxDepth = %d, %v; want 1, true", value, ok)
	}
}

func TestGeneratedThreadStartParamsNormalizesLegacyDynamicTools(t *testing.T) {
	var params ThreadStartParams
	err := json.Unmarshal([]byte(`{
		"dynamicTools": [
			{
				"namespace": "workspace",
				"name": "search",
				"description": "Search files",
				"inputSchema": {"type":"object"},
				"exposeToContext": false
			}
		]
	}`), &params)
	if err != nil {
		t.Fatal(err)
	}
	tools, ok := params.DynamicTools.Value()
	if !ok || len(tools) != 1 {
		t.Fatalf("DynamicTools = %#v, %v; want one normalized tool", tools, ok)
	}
	if tools[0].TypeValue != "namespace" {
		t.Fatalf("tool type = %q, want namespace", tools[0].TypeValue)
	}
	namespaceName, ok := tools[0].Name.Value()
	if !ok || namespaceName != "workspace" {
		t.Fatalf("namespace name = %q, %v; want workspace, true", namespaceName, ok)
	}
	namespaceTools, ok := tools[0].Tools.Value()
	if !ok || len(namespaceTools) != 1 {
		t.Fatalf("namespace tools = %#v, %v; want one function", namespaceTools, ok)
	}
	if namespaceTools[0].TypeValue != "function" {
		t.Fatalf("namespace tool type = %q, want function", namespaceTools[0].TypeValue)
	}
	toolName, ok := namespaceTools[0].Name.Value()
	if !ok || toolName != "search" {
		t.Fatalf("function name = %q, %v; want search, true", toolName, ok)
	}
	deferLoading, ok := namespaceTools[0].DeferLoading.Value()
	if !ok || !deferLoading {
		t.Fatalf("deferLoading = %v, %v; want true, true", deferLoading, ok)
	}
}

func TestGeneratedNamedScalarDefinitionsDecodeAsJSONScalars(t *testing.T) {
	var response InitializeResponse
	err := json.Unmarshal([]byte(`{
		"activeProtocolMode":"experimental",
		"codexHome":"/tmp/codex",
		"experimentalManifestDigest":"em",
		"experimentalProtocolDigest":"ep",
		"experimentalSchemaDigest":"es",
		"platformFamily":"unix",
		"platformOs":"linux",
		"stableManifestDigest":"sm",
		"stableProtocolDigest":"sp",
		"stableSchemaDigest":"ss",
		"userAgent":"codex-test"
	}`), &response)
	if err != nil {
		t.Fatal(err)
	}
	if string(response.CodexHome) != "/tmp/codex" {
		t.Fatalf("CodexHome = %q, want /tmp/codex", response.CodexHome)
	}

	encoded, err := json.Marshal(response.CodexHome)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `"/tmp/codex"` {
		t.Fatalf("encoded CodexHome = %s, want JSON string", encoded)
	}
}

func TestGeneratedJSONRPCUnionPreservesRawParamsAndTypedDecode(t *testing.T) {
	var request ClientRequest
	if err := json.Unmarshal([]byte(`{"id":1,"method":"thread/start","params":{"model":"gpt-5","workingDirectory":"/tmp"}}`), &request); err != nil {
		t.Fatal(err)
	}
	if request.Method != "thread/start" || !strings.Contains(string(request.Params), `"model"`) {
		t.Fatalf("request = %#v, params = %s", request, request.Params)
	}
	params, ok, err := request.ThreadStartParams()
	if err != nil {
		t.Fatal(err)
	}
	if !ok {
		t.Fatal("ThreadStartParams accessor did not match thread/start")
	}
	model, ok := params.Model.Value()
	if !ok || model != "gpt-5" {
		t.Fatalf("model = %q, %v; want gpt-5", model, ok)
	}

	var future ClientRequest
	if err := json.Unmarshal([]byte(`{"id":"future","method":"future/method","params":{"x":1}}`), &future); err != nil {
		t.Fatal(err)
	}
	if future.Method != "future/method" || string(future.Params) != `{"x":1}` {
		t.Fatalf("future = %#v params=%s", future, future.Params)
	}
}

func TestGeneratedJSONRPCUnionAllowsNoParamClientRequest(t *testing.T) {
	var omitted ClientRequest
	if err := json.Unmarshal([]byte(`{"id":1,"method":"memory/reset"}`), &omitted); err != nil {
		t.Fatal(err)
	}
	if omitted.Method != "memory/reset" || len(omitted.Params) != 0 {
		t.Fatalf("omitted = %#v params=%s", omitted, omitted.Params)
	}
	encoded, err := json.Marshal(omitted)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(encoded), `"params"`) {
		t.Fatalf("encoded omitted no-param request with params: %s", encoded)
	}

	var explicitNull ClientRequest
	if err := json.Unmarshal([]byte(`{"id":1,"method":"memory/reset","params":null}`), &explicitNull); err != nil {
		t.Fatal(err)
	}
	if string(explicitNull.Params) != "null" {
		t.Fatalf("explicit null params = %s, want null", explicitNull.Params)
	}
	encoded, err = json.Marshal(explicitNull)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(encoded), `"params":null`) {
		t.Fatalf("encoded explicit-null no-param request = %s, want params:null", encoded)
	}
}

func TestGeneratedJSONRPCUnionRequiresMethodDiscriminator(t *testing.T) {
	var request ClientRequest
	err := json.Unmarshal([]byte(`{"id":1,"params":{}}`), &request)
	var decodeErr DecodeError
	if !errors.As(err, &decodeErr) || decodeErr.Field != "method" {
		t.Fatalf("err = %v, want DecodeError for method", err)
	}
}

func TestGeneratedJSONRPCMessageUsesTypedVariantsAndRawFallback(t *testing.T) {
	request := NewJSONRPCRequestMessage(JSONRPCRequest{
		ID:     IntRequestID(1),
		Method: "thread/start",
		Params: json.RawMessage(`{"threadId":"thread-1"}`),
	})
	encoded, err := json.Marshal(request)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `{"id":1,"method":"thread/start","params":{"threadId":"thread-1"}}` {
		t.Fatalf("encoded request = %s", encoded)
	}

	var decoded JSONRPCMessage
	if err := json.Unmarshal(encoded, &decoded); err != nil {
		t.Fatal(err)
	}
	gotRequest, ok := decoded.JSONRPCRequest()
	if !ok {
		t.Fatal("decoded message is not a JSON-RPC request")
	}
	if gotRequest.Method != "thread/start" || string(gotRequest.Params) != `{"threadId":"thread-1"}` {
		t.Fatalf("request = %#v", gotRequest)
	}

	for _, tc := range []struct {
		name           string
		payload        string
		exactRoundTrip bool
		checkKind      func(JSONRPCMessage) bool
	}{
		{
			name:    "notification",
			payload: `{"method":"initialized"}`,
			checkKind: func(message JSONRPCMessage) bool {
				notification, ok := message.JSONRPCNotification()
				return ok && notification.Method == "initialized"
			},
		},
		{
			name:    "response",
			payload: `{"id":1,"result":{"ok":true}}`,
			checkKind: func(message JSONRPCMessage) bool {
				response, ok := message.JSONRPCResponse()
				return ok && string(response.Result) == `{"ok":true}`
			},
		},
		{
			name:    "error",
			payload: `{"id":1,"error":{"code":-32603,"message":"internal"}}`,
			checkKind: func(message JSONRPCMessage) bool {
				responseError, ok := message.JSONRPCError()
				return ok && responseError.Error.Code == -32603
			},
		},
		{
			name:           "raw fallback",
			payload:        `{"jsonrpc":"2.0","future":true}`,
			exactRoundTrip: true,
			checkKind: func(message JSONRPCMessage) bool {
				return string(message.RawJSON) == `{"jsonrpc":"2.0","future":true}`
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var message JSONRPCMessage
			if err := json.Unmarshal([]byte(tc.payload), &message); err != nil {
				t.Fatal(err)
			}
			if !tc.checkKind(message) {
				t.Fatalf("message %#v did not match %s", message, tc.name)
			}
			encoded, err := json.Marshal(message)
			if err != nil {
				t.Fatal(err)
			}
			if tc.exactRoundTrip {
				if string(encoded) != tc.payload {
					t.Fatalf("encoded = %s, want %s", encoded, tc.payload)
				}
			} else {
				assertJSONEqual(t, encoded, tc.payload)
			}
		})
	}
}

func TestGeneratedJSONRPCResponseAllowsNullResult(t *testing.T) {
	var response JSONRPCResponse
	if err := json.Unmarshal([]byte(`{"id":1,"result":null}`), &response); err != nil {
		t.Fatal(err)
	}
	if string(response.Result) != `null` {
		t.Fatalf("Result = %s, want null", response.Result)
	}
	encoded, err := json.Marshal(response)
	if err != nil {
		t.Fatal(err)
	}
	assertJSONEqual(t, encoded, `{"id":1,"result":null}`)
}

func TestGeneratedMcpElicitationPrimitiveSchemaUsesTypedUnionAndRawFallback(t *testing.T) {
	var primitive McpElicitationPrimitiveSchema
	if err := json.Unmarshal([]byte(`{"type":"boolean","title":"Enabled"}`), &primitive); err != nil {
		t.Fatal(err)
	}
	booleanSchema, ok := primitive.McpElicitationBooleanSchema()
	if !ok {
		t.Fatalf("primitive = %#v, want boolean schema variant", primitive)
	}
	title, ok := booleanSchema.Title.Value()
	if !ok || title != "Enabled" {
		t.Fatalf("Title = %q, %v; want Enabled, true", title, ok)
	}
	encoded, err := json.Marshal(primitive)
	if err != nil {
		t.Fatal(err)
	}
	assertJSONEqual(t, encoded, `{"type":"boolean","title":"Enabled"}`)

	var future McpElicitationPrimitiveSchema
	if err := json.Unmarshal([]byte(`{"type":"future","x":1}`), &future); err != nil {
		t.Fatal(err)
	}
	if string(future.RawJSON) != `{"type":"future","x":1}` {
		t.Fatalf("RawJSON = %s, want future payload", future.RawJSON)
	}
	encoded, err = json.Marshal(future)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `{"type":"future","x":1}` {
		t.Fatalf("encoded = %s, want future payload", encoded)
	}
}

func TestGeneratedStringEnumAppliesSerdeVariantAliases(t *testing.T) {
	var reviewer ApprovalsReviewer
	if err := json.Unmarshal([]byte(`"guardian_subagent"`), &reviewer); err != nil {
		t.Fatal(err)
	}
	if reviewer != ApprovalsReviewerAutoReview {
		t.Fatalf("reviewer = %q, want %q", reviewer, ApprovalsReviewerAutoReview)
	}
	encoded, err := json.Marshal(reviewer)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `"auto_review"` {
		t.Fatalf("encoded decoded alias = %s, want canonical auto_review", encoded)
	}

	encoded, err = json.Marshal(ApprovalsReviewer("guardian_subagent"))
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `"auto_review"` {
		t.Fatalf("encoded direct alias = %s, want canonical auto_review", encoded)
	}

	var future ApprovalsReviewer
	if err := json.Unmarshal([]byte(`"future_reviewer"`), &future); err != nil {
		t.Fatal(err)
	}
	if future != ApprovalsReviewer("future_reviewer") {
		t.Fatalf("future = %q, want preserved unknown value", future)
	}
	encoded, err = json.Marshal(future)
	if err != nil {
		t.Fatal(err)
	}
	if string(encoded) != `"future_reviewer"` {
		t.Fatalf("encoded future = %s, want preserved unknown value", encoded)
	}
}

// dynamicToolCallResponseVariants lists which accessors of a DynamicToolCallResponse hold
// a value, so a test can require exactly one.
func dynamicToolCallResponseVariants(response DynamicToolCallResponse) []string {
	var variants []string
	if _, ok := response.ContentItems(); ok {
		variants = append(variants, "contentItems")
	}
	if _, ok := response.StructuredContent(); ok {
		variants = append(variants, "structuredContent")
	}
	if _, ok := response.ErrorMessage(); ok {
		variants = append(variants, "errorMessage")
	}
	if len(response.RawJSON) > 0 {
		variants = append(variants, "raw")
	}
	return variants
}

func TestGeneratedDynamicToolCallResponseRoundTripsEachVariant(t *testing.T) {
	for _, tc := range []struct {
		name     string
		response DynamicToolCallResponse
		wire     string
		variant  string
	}{
		{
			name: "content items",
			response: NewDynamicToolCallResponseContentItems(DynamicToolCallContentItems{
				ContentItems: []DynamicToolCallOutputContentItem{{TypeValue: "inputText", Text: SomeNonNull("done")}},
				Success:      true,
			}),
			wire:    `{"contentItems":[{"type":"inputText","text":"done"}],"success":true}`,
			variant: "contentItems",
		},
		{
			name: "structured content",
			response: NewDynamicToolCallResponseStructuredContent(DynamicToolCallResponseStructuredContent{
				StructuredContent: json.RawMessage(`{"rows":[1,2]}`),
				Success:           true,
			}),
			wire:    `{"structuredContent":{"rows":[1,2]},"success":true}`,
			variant: "structuredContent",
		},
		{
			name:     "error message",
			response: NewDynamicToolCallResponseErrorMessage(DynamicToolCallResponseErrorMessage{ErrorMessage: "tool failed"}),
			wire:     `{"errorMessage":"tool failed","success":false}`,
			variant:  "errorMessage",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			encoded, err := json.Marshal(tc.response)
			if err != nil {
				t.Fatal(err)
			}
			assertJSONEqual(t, encoded, tc.wire)

			var decoded DynamicToolCallResponse
			if err := json.Unmarshal([]byte(tc.wire), &decoded); err != nil {
				t.Fatal(err)
			}
			if got := dynamicToolCallResponseVariants(decoded); !reflect.DeepEqual(got, []string{tc.variant}) {
				t.Fatalf("decoded variants = %v, want [%s]", got, tc.variant)
			}
			if !reflect.DeepEqual(decoded, tc.response) {
				t.Fatalf("decoded = %#v, want %#v", decoded, tc.response)
			}
			reencoded, err := json.Marshal(decoded)
			if err != nil {
				t.Fatal(err)
			}
			assertJSONEqual(t, reencoded, tc.wire)
		})
	}
}

func TestGeneratedDynamicToolCallResponseRejectsInvalidReplies(t *testing.T) {
	for _, tc := range []struct {
		name    string
		payload string
		want    string
	}{
		{name: "two result keys", payload: `{"contentItems":[],"errorMessage":"x","success":false}`, want: "matches multiple DynamicToolCallResponse variants"},
		{name: "null result key still counts", payload: `{"contentItems":null,"structuredContent":{},"success":true}`, want: "matches multiple DynamicToolCallResponse variants"},
		{name: "error with success", payload: `{"errorMessage":"x","success":true}`, want: "must be false"},
		{name: "missing success", payload: `{"structuredContent":{}}`, want: "success"},
		{name: "bad content items", payload: `{"contentItems":"x","success":true}`, want: "contentItems"},
		{name: "null", payload: `null`, want: "cannot be null"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var decoded DynamicToolCallResponse
			err := json.Unmarshal([]byte(tc.payload), &decoded)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("Unmarshal(%s) error = %v, want %q", tc.payload, err, tc.want)
			}
		})
	}

	if _, err := json.Marshal(NewDynamicToolCallResponseErrorMessage(DynamicToolCallResponseErrorMessage{ErrorMessage: "x", Success: true})); err == nil || !strings.Contains(err.Error(), "must be false") {
		t.Fatalf("Marshal(error with success) error = %v, want must be false", err)
	}
	if _, err := json.Marshal(DynamicToolCallResponse{}); err == nil || !strings.Contains(err.Error(), "empty DynamicToolCallResponse") {
		t.Fatalf("Marshal(empty) error = %v, want empty DynamicToolCallResponse", err)
	}
}

func TestGeneratedDynamicToolCallResponseKeepsUnknownShapeRaw(t *testing.T) {
	payload := `{"futureResult":{"kind":"x"},"success":true}`
	var decoded DynamicToolCallResponse
	if err := json.Unmarshal([]byte(payload), &decoded); err != nil {
		t.Fatal(err)
	}
	if got := dynamicToolCallResponseVariants(decoded); !reflect.DeepEqual(got, []string{"raw"}) {
		t.Fatalf("decoded variants = %v, want [raw]", got)
	}
	encoded, err := json.Marshal(decoded)
	if err != nil {
		t.Fatal(err)
	}
	assertJSONEqual(t, encoded, payload)
}

func decodeThreadListItem(t *testing.T, payload string) ThreadListItem {
	t.Helper()
	var item ThreadListItem
	if err := json.Unmarshal([]byte(payload), &item); err != nil {
		t.Fatalf("Unmarshal(%s): %v", payload, err)
	}
	encoded, err := json.Marshal(item)
	if err != nil {
		t.Fatalf("Marshal(%s): %v", payload, err)
	}
	assertJSONEqual(t, encoded, payload)
	return item
}

func TestGeneratedThreadListItemDecodesPlainThreadItemsAsThreadItem(t *testing.T) {
	for _, tc := range []struct {
		name     string
		payload  string
		itemType string
	}{
		{name: "agent message", payload: `{"type":"agentMessage","id":"item-1","text":"hello","startedAtMs":1,"completedAtMs":2}`, itemType: "agentMessage"},
		{name: "user message with inline image", payload: `{"type":"userMessage","id":"item-2","clientId":null,"content":[{"type":"text","text":"look"},{"type":"image","url":"data:image/png;base64,AAAA"}]}`, itemType: "userMessage"},
		{name: "image generation with result", payload: `{"type":"imageGeneration","id":"item-3","status":"completed","revisedPrompt":null,"result":"AAAA"}`, itemType: "imageGeneration"},
		{name: "unknown item type", payload: `{"type":"futureItem","id":"item-4"}`, itemType: "futureItem"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			item := decodeThreadListItem(t, tc.payload)
			threadItem, ok := item.ThreadItem()
			if !ok {
				t.Fatalf("item = %#v, want the ThreadItem variant", item)
			}
			if threadItem.TypeValue != tc.itemType {
				t.Fatalf("ThreadItem type = %q, want %q", threadItem.TypeValue, tc.itemType)
			}
			if _, deferred := item.Deferred(); deferred || len(item.RawJSON) > 0 {
				t.Fatalf("item = %#v, want only the ThreadItem variant", item)
			}
		})
	}

	item := decodeThreadListItem(t, `{"type":"agentMessage","id":"item-1","text":"hello"}`)
	threadItem, _ := item.ThreadItem()
	if text, ok := threadItem.Text.Value(); !ok || text != "hello" {
		t.Fatalf("agent message text = %q, %v", text, ok)
	}
}

func TestGeneratedThreadListItemDecodesDeferredImages(t *testing.T) {
	imageRef := `{"turnId":"turn-1","itemId":"item-5","index":1,"width":2,"height":3,"sourceKey":null}`

	userMessage := decodeThreadListItem(t, `{"type":"userMessage","id":"item-5","clientId":"client-1","content":[{"type":"text","text":"look"},{"type":"image","imageRef":`+imageRef+`,"detail":null}],"startedAtMs":1}`)
	if _, ok := userMessage.ThreadItem(); ok {
		t.Fatal("a userMessage with a deferred image decoded as a plain ThreadItem")
	}
	deferred, ok := userMessage.Deferred()
	if !ok || deferred.TypeValue != "userMessage" {
		t.Fatalf("item = %#v, want the deferred userMessage variant", userMessage)
	}
	content, ok := deferred.Content.Value()
	if !ok || len(content) != 2 {
		t.Fatalf("deferred content = %#v, %v", content, ok)
	}
	if input, ok := content[0].UserInput(); !ok || input.TypeValue != "text" {
		t.Fatalf("content[0] = %#v, want a text input", content[0])
	}
	deferredImage, ok := content[1].DeferredImageInput()
	if !ok {
		t.Fatalf("content[1] = %#v, want a deferred image", content[1])
	}
	if ref, ok := deferredImage.ImageRef.Value(); !ok || ref.ItemID != "item-5" || ref.Index != 1 {
		t.Fatalf("deferred image ref = %#v, %v", ref, ok)
	}

	imageGeneration := decodeThreadListItem(t, `{"type":"imageGeneration","id":"item-6","status":"completed","revisedPrompt":null,"imageRef":`+imageRef+`,"transparentBackground":null,"failure":null,"generationId":null}`)
	deferred, ok = imageGeneration.Deferred()
	if !ok || deferred.TypeValue != "imageGeneration" {
		t.Fatalf("item = %#v, want the deferred imageGeneration variant", imageGeneration)
	}
	if ref, ok := deferred.ImageRef.Value(); !ok || ref.TurnID != "turn-1" {
		t.Fatalf("deferred image generation ref = %#v, %v", ref, ok)
	}
}

func TestGeneratedThreadListItemKeepsUnmatchedShapesRaw(t *testing.T) {
	// A known item type missing a required field matches neither variant.
	item := decodeThreadListItem(t, `{"type":"agentMessage","id":"item-7"}`)
	if _, ok := item.ThreadItem(); ok {
		t.Fatalf("item = %#v, want the raw fallback", item)
	}
	if _, ok := item.Deferred(); ok {
		t.Fatalf("item = %#v, want the raw fallback", item)
	}
	if len(item.RawJSON) == 0 {
		t.Fatalf("item = %#v, want the raw fallback", item)
	}
	var null ThreadListItem
	if err := json.Unmarshal([]byte(`null`), &null); err == nil {
		t.Fatal("ThreadListItem accepted null")
	}
	if _, err := json.Marshal(ThreadListItem{}); err == nil {
		t.Fatal("an empty ThreadListItem marshaled")
	}
}

func TestGeneratedThreadListResponsesDecodeTypedItems(t *testing.T) {
	var turns ThreadTurnsListResponse
	turnsPayload := `{"data":[{"id":"turn-1","status":"completed","items":[{"type":"agentMessage","id":"item-1","text":"hello"},{"type":"imageGeneration","id":"item-2","status":"completed","revisedPrompt":null,"imageRef":{"turnId":"turn-1","itemId":"item-2","index":0,"width":null,"height":null,"sourceKey":null}}]}],"nextCursor":null}`
	if err := json.Unmarshal([]byte(turnsPayload), &turns); err != nil {
		t.Fatal(err)
	}
	if len(turns.Data) != 1 || len(turns.Data[0].Items) != 2 {
		t.Fatalf("turns = %#v", turns)
	}
	if item, ok := turns.Data[0].Items[0].ThreadItem(); !ok || item.TypeValue != "agentMessage" {
		t.Fatalf("turn item 0 = %#v, want a typed agentMessage", turns.Data[0].Items[0])
	}
	if item, ok := turns.Data[0].Items[1].Deferred(); !ok || item.TypeValue != "imageGeneration" {
		t.Fatalf("turn item 1 = %#v, want a deferred imageGeneration", turns.Data[0].Items[1])
	}

	var items ThreadItemsListResponse
	if err := json.Unmarshal([]byte(`{"data":[{"turnId":"turn-1","item":{"type":"agentMessage","id":"item-1","text":"hello"}}]}`), &items); err != nil {
		t.Fatal(err)
	}
	if len(items.Data) != 1 {
		t.Fatalf("items = %#v", items)
	}
	if item, ok := items.Data[0].Item.ThreadItem(); !ok || item.TypeValue != "agentMessage" {
		t.Fatalf("entry item = %#v, want a typed agentMessage", items.Data[0].Item)
	}
}

func isOneOf(value string, options ...string) bool {
	for _, option := range options {
		if value == option {
			return true
		}
	}
	return false
}

func assertJSONEqual(t *testing.T, got []byte, want string) {
	t.Helper()
	var gotValue any
	if err := json.Unmarshal(got, &gotValue); err != nil {
		t.Fatal(err)
	}
	var wantValue any
	if err := json.Unmarshal([]byte(want), &wantValue); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(gotValue, wantValue) {
		t.Fatalf("encoded = %s, want JSON-equivalent %s", got, want)
	}
}
