package protocodex

import (
	"encoding/json"
	"go/format"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func testManifestPath(t *testing.T) string {
	t.Helper()
	return filepath.Join("manifest", "app_server_protocol_manifest.json")
}

func TestRenderMixedStringObjectUnionPreservesBothWireShapes(t *testing.T) {
	schema := Schema{OneOf: []Schema{
		{Type: "string", Enum: []json.RawMessage{json.RawMessage(`"never"`)}},
		{
			Type:       "object",
			Required:   []string{"granular"},
			Properties: map[string]Schema{"granular": {Type: "object"}},
		},
	}}
	rendered := mustRenderDefinitionType(t, "AskForApproval", "AskForApproval", schema, map[string]string{}, nil, nil, nil)
	for _, required := range []string{
		"StringValue string",
		`AskForApprovalNever = AskForApproval{StringValue: "never"}`,
		"var stringValue string",
		"return json.Marshal(v.StringValue)",
	} {
		if !strings.Contains(rendered, required) {
			t.Fatalf("mixed string/object union rendering missing %q\n%s", required, rendered)
		}
	}
}

func TestRenderAnyOfOpenStringObjectUnionPreservesRawFallback(t *testing.T) {
	schema := Schema{AnyOf: []Schema{
		{Type: "string", Enum: []json.RawMessage{json.RawMessage(`"other"`)}},
		{
			Type:       "object",
			Required:   []string{"httpConnectionFailed"},
			Properties: map[string]Schema{"httpConnectionFailed": {Type: "object"}},
		},
		{Types: []string{"string", "object"}},
	}}
	rendered := mustRenderDefinitionType(t, "CodexErrorInfo", "CodexErrorInfo", schema, map[string]string{}, nil, nil, nil)
	for _, required := range []string{
		"StringValue string",
		"HttpConnectionFailed OptionalNonNull[map[string]json.RawMessage]",
		"RawJSON json.RawMessage",
		"v.RawJSON = append(v.RawJSON[:0], data...)",
	} {
		if !strings.Contains(rendered, required) {
			t.Fatalf("open anyOf union rendering missing %q\n%s", required, rendered)
		}
	}
	if strings.Contains(rendered, "type CodexErrorInfo = json.RawMessage") {
		t.Fatalf("open anyOf union degraded to json.RawMessage\n%s", rendered)
	}
}

func TestRenderUnconstrainedPropertiesAcceptNull(t *testing.T) {
	schema := Schema{
		Type:     "object",
		Required: []string{"event", "settings"},
		Properties: map[string]Schema{
			"banner":   {Description: "Optional backend-owned value."},
			"event":    {},
			"settings": {Type: "object"},
		},
	}
	rendered := mustRenderDefinitionType(t, "Sample", "Sample", schema, map[string]string{}, nil, nil, nil)
	for _, field := range []string{"banner", "event"} {
		if spec := objectSpecEntry(rendered, field); spec == "" || strings.Contains(spec, "fieldRejectNull") {
			t.Fatalf("unconstrained property %q rejects null (objectSpec entry %q)\n%s", field, spec, rendered)
		}
		if strings.Contains(rendered, `DecodeError{Field: "`+field+`", Reason: "cannot be null"}`) {
			t.Fatalf("unconstrained property %q rejects null when marshaled\n%s", field, rendered)
		}
	}
	if spec := objectSpecEntry(rendered, "settings"); !strings.Contains(spec, "fieldRejectNull") {
		t.Fatalf("object property lost its null check (objectSpec entry %q)\n%s", spec, rendered)
	}
}

// objectSpecEntry returns the objectSpec line rendered for a wire field.
func objectSpecEntry(rendered, wireName string) string {
	for _, line := range strings.Split(rendered, "\n") {
		if strings.HasPrefix(strings.TrimSpace(line), `{name: "`+wireName+`"`) {
			return strings.TrimSpace(line)
		}
	}
	return ""
}

func TestSchemaIsUnconstrained(t *testing.T) {
	falseSchema := false
	minimum := json.Number("0")
	for _, tc := range []struct {
		name   string
		schema Schema
		want   bool
	}{
		{name: "empty", schema: Schema{}, want: true},
		{name: "annotations only", schema: Schema{Title: "T", Description: "D"}, want: true},
		{name: "boolean", schema: Schema{BooleanSchema: &falseSchema}},
		{name: "ref", schema: Schema{Ref: "#/definitions/X"}},
		{name: "type", schema: Schema{Type: "string", Types: []string{"string"}}},
		{name: "format", schema: Schema{Format: "int64"}},
		{name: "enum", schema: Schema{Enum: []json.RawMessage{json.RawMessage(`"a"`)}}},
		{name: "anyOf", schema: Schema{AnyOf: []Schema{{Type: "string"}}}},
		{name: "items", schema: Schema{Items: &Schema{}}},
		{name: "minimum", schema: Schema{Minimum: &minimum}},
		{name: "const", schema: Schema{Const: json.RawMessage(`false`)}},
	} {
		if got := schemaIsUnconstrained(tc.schema); got != tc.want {
			t.Errorf("%s: schemaIsUnconstrained = %v, want %v", tc.name, got, tc.want)
		}
	}
}

func TestRenderTaggedObjectUnionRequiresOnlyTheDiscriminatorGlobally(t *testing.T) {
	schema := Schema{OneOf: []Schema{
		{
			Type:     "object",
			Required: []string{"type", "id", "text"},
			Properties: map[string]Schema{
				"type": {Type: "string", Enum: []json.RawMessage{json.RawMessage(`"agentMessage"`)}},
				"id":   {Type: "string"},
				"text": {Type: "string"},
			},
		},
		{
			Type:     "object",
			Required: []string{"type", "id", "kind"},
			Properties: map[string]Schema{
				"type": {Type: "string", Enum: []json.RawMessage{json.RawMessage(`"subAgentActivity"`)}},
				"id":   {Type: "string"},
				"kind": {Type: "string"},
			},
		},
	}}
	rendered := mustRenderDefinitionType(t, "ThreadItem", "ThreadItem", schema, map[string]string{}, nil, nil, nil)
	if !strings.Contains(rendered, "Kind OptionalNonNull[string]") {
		t.Fatalf("variant-only kind field must remain optional in the merged struct\n%s", rendered)
	}
	if strings.Contains(rendered, `{name: "kind", flags: fieldRequired`) {
		t.Fatalf("variant-only kind field was required before discriminator dispatch\n%s", rendered)
	}
}

func TestRenderTaggedObjectUnionIncludesNestedAnyOfFields(t *testing.T) {
	schema := Schema{OneOf: []Schema{
		{
			Type:     "object",
			Required: []string{"type"},
			Properties: map[string]Schema{
				"type": {Type: "string", Enum: []json.RawMessage{json.RawMessage(`"image"`)}},
			},
			AnyOf: []Schema{
				{Type: "object", Required: []string{"url"}, Properties: map[string]Schema{"url": {Type: "string"}}},
				{Type: "object", Required: []string{"fileId"}, Properties: map[string]Schema{"fileId": {Type: "string"}}},
			},
		},
	}}
	rendered := mustRenderDefinitionType(t, "UserInput", "UserInput", schema, map[string]string{}, nil, nil, nil)
	for _, required := range []string{
		"URL OptionalNonNull[string]",
		"FileID OptionalNonNull[string]",
		"taggedAnyOfVariant0Matches",
		"does not match any anyOf variant for type image",
		`{name: "fileId", flags: fieldNonNullOptional, anyOfTags: []string{"\"image\""}}`,
	} {
		if !strings.Contains(rendered, required) {
			t.Fatalf("nested anyOf rendering missing %q\n%s", required, rendered)
		}
	}
}

func mustRenderDefinitionType(t *testing.T, name, key string, schema Schema, names map[string]string, serdeShapes map[string]SerdeShape, manifest *Manifest, bundle *SchemaBundle) string {
	t.Helper()
	rendered, _, err := renderDefinitionType(name, key, schema, names, serdeShapes, manifest, bundle)
	if err != nil {
		t.Fatal(err)
	}
	return rendered
}

func TestGoFieldNameKeepsWordsStartingWithIdAndV2(t *testing.T) {
	if got := goFieldName("identityKey"); got != "IdentityKey" {
		t.Fatalf("identityKey = %q, want IdentityKey", got)
	}
	if got := goFieldName("v2ConsolidatedThreads"); got != "V2ConsolidatedThreads" {
		t.Fatalf("v2ConsolidatedThreads = %q, want V2ConsolidatedThreads", got)
	}
}

func TestRenderTaggedObjectUnionDisambiguatesCollidingFieldNames(t *testing.T) {
	schema := Schema{OneOf: []Schema{
		{
			Type:     "object",
			Required: []string{"type", "turnId"},
			Properties: map[string]Schema{
				"type":   {Type: "string", Enum: []json.RawMessage{json.RawMessage(`"item"`)}},
				"turnId": {Type: "string"},
			},
		},
		{
			Type:     "object",
			Required: []string{"type", "turn_id"},
			Properties: map[string]Schema{
				"type":    {Type: "string", Enum: []json.RawMessage{json.RawMessage(`"turnStarted"`)}},
				"turn_id": {Type: "string"},
			},
		},
	}}
	rendered := mustRenderDefinitionType(t, "ThreadTimelineEntry", "v2/ThreadTimelineEntry", schema, map[string]string{}, nil, nil, nil)
	for _, required := range []string{
		"TurnID OptionalNonNull[string]",
		"TurnIDSnakeCase OptionalNonNull[string]",
		`json:"turnId,omitzero"`,
		`json:"turn_id,omitzero"`,
	} {
		if !strings.Contains(rendered, required) {
			t.Fatalf("colliding fields were not rendered distinctly; missing %q\n%s", required, rendered)
		}
	}
}

func TestGenerateWritesProtocol(t *testing.T) {
	out := filepath.Join(t.TempDir(), "protocol")
	rootOut := t.TempDir()
	err := Generate(GenerateOptions{
		Mode:                   "both",
		StableSchemaRoot:       filepath.Join("..", "..", "..", "..", "codex-rs", "app-server-protocol", "schema"),
		ExperimentalSchemaRoot: "schema-experimental",
		ManifestPath:           testManifestPath(t),
		OutDir:                 out,
		RootOutDir:             rootOut,
	})
	if err != nil {
		t.Fatal(err)
	}

	types := readGeneratedFile(t, out, "types_generated.go")
	for _, required := range []string{
		"type AppScreenshot struct",
		"type ActiveProtocolMode string",
		"type ThreadTimelineListParams struct",
		"type ThreadAttachment struct",
		"type TurnSettingsUpdateParams struct",
		"type UserVerificationRPCError struct",
		"FileID",
		"Optional[string]",
		"UserPrompt",
		"type FileSystemSpecialPath struct",
		"type JSONRPCMessage struct",
		"NewJSONRPCRequestMessage",
		"func (v JSONRPCMessage) JSONRPCRequest()",
		"type ForcedChatgptWorkspaceIDs = json.RawMessage",
		"type FunctionCallOutputBody = json.RawMessage",
		"type ReasoningSummary = json.RawMessage",
		"type V2RequestID = json.RawMessage",
		"type ResourceContent = json.RawMessage",
		"type ThreadListCwdFilter = json.RawMessage",
		"type NullableGetAccountRateLimitsParams = Optional[GetAccountRateLimitsParams]",
		"type NullableGetAccountTokenUsageParams = Optional[GetAccountTokenUsageParams]",
		"type NullableRemoteControlDisableParams = Optional[RemoteControlDisableParams]",
		"type NullableRemoteControlEnableParams = Optional[RemoteControlEnableParams]",
		"type DynamicToolCallResponse struct {",
		"func NewDynamicToolCallResponseContentItems(value DynamicToolCallContentItems) DynamicToolCallResponse {",
		"func (v DynamicToolCallResponse) ErrorMessage() (DynamicToolCallResponseErrorMessage, bool) {",
		"type ThreadListItem struct {",
		"func (v ThreadListItem) ThreadItem() (ThreadItem, bool) {",
		"func (v ThreadListItem) Deferred() (ThreadListItemDeferred, bool) {",
	} {
		if !strings.Contains(types, required) {
			t.Fatalf("types_generated.go missing %q\n%s", required, generatedExcerpt(types, "type AppScreenshot struct"))
		}
	}
	for _, untyped := range []string{
		"type DynamicToolCallResponse = json.RawMessage",
		"type ThreadListItem = json.RawMessage",
	} {
		if strings.Contains(types, untyped) {
			t.Fatalf("types_generated.go renders a mixed $ref/inline union untyped: %q", untyped)
		}
	}
	for _, forbidden := range []string{
		"type MockExperimentalMethodParams",
		"type MockExperimentalMethodResponse",
		"type GetConversationSummaryParams",
		"func (v ClientRequest) GetConversationSummaryParams()",
		"type GitDiffToRemoteParams",
		"func (v ClientRequest) GitDiffToRemoteParams()",
		"type GetAuthStatusParams",
		"func (v ClientRequest) GetAuthStatusParams()",
		"type ApplyPatchApprovalParams",
		"func (v ServerRequest) ApplyPatchApprovalParams()",
		"type ExecCommandApprovalParams",
		"func (v ServerRequest) ExecCommandApprovalParams()",
		"type JSONRPCMessage json.RawMessage",
		"type V2AbsolutePathBuf string",
	} {
		if strings.Contains(types, forbidden) {
			t.Fatalf("types_generated.go leaked non-public protocol surface %q", forbidden)
		}
	}

	rawClient := readGeneratedFile(t, out, "raw_client.go")
	for _, required := range []string{
		"func (c RawClient) ThreadStart(",
		"func (c RawClient) ThreadAttachmentAdd(",
		"func (c RawClient) ThreadTimelineList(",
		"func (c RawClient) TurnSettingsUpdate(",
		"func (c RawClient) UserVerificationVerify(",
		"func (c RawClient) MemoryStatus(",
		"func (c RawClient) RolloutCompress(ctx context.Context)",
		"func (c RawClient) AccountRateLimitsRead(ctx context.Context)",
		"func (c RawClient) AccountRateLimitsReadWithParams(ctx context.Context, params NullableGetAccountRateLimitsParams)",
		"if params.IsSet() {\n\t\tcallParams = params\n\t}",
	} {
		if !strings.Contains(rawClient, required) {
			t.Fatalf("raw client missing %q", required)
		}
	}
	if strings.Contains(rawClient, "func (c RawClient) Initialize(") {
		t.Fatal("raw client must not expose Initialize")
	}

	metadata := readGeneratedFile(t, out, "metadata.go")
	if !strings.Contains(metadata, "StableProtocolDigest") || !strings.Contains(metadata, "ExperimentalProtocolDigest") {
		t.Fatal("metadata missing digest constants")
	}
	for _, required := range []string{
		"MaxAdditionalContextEntries",
		"MaxAdditionalContextKeyBytes",
		"MaxAdditionalContextValueBytes",
		"MaxAdditionalContextTotalBytes",
	} {
		if !strings.Contains(metadata, required) {
			t.Fatalf("metadata.go missing %q", required)
		}
	}
	for _, required := range []string{
		"Retry: \"neverRetryAfterWrite\"",
		"ExperimentalFields: []ExperimentalFieldMetadata",
		"thread/start.allowProviderModelFallback",
	} {
		if !strings.Contains(metadata, required) {
			t.Fatalf("metadata.go missing %q", required)
		}
	}
	if strings.Contains(metadata, "mock/experimentalMethod") {
		t.Fatal("metadata.go leaked internal-test-only mock method")
	}

	clientNotifications := readGeneratedFile(t, out, "client_notifications.go")
	for _, required := range []string{
		"type ClientNotification struct",
		"type InitializedNotification struct",
		"NewInitializedNotification",
		"func (n ClientNotification) MarshalJSON()",
	} {
		if !strings.Contains(clientNotifications, required) {
			t.Fatalf("client_notifications.go missing %q", required)
		}
	}

	serverNotifications := readGeneratedFile(t, out, "server_notification_metadata.go")
	for _, required := range []string{
		"type ServerNotificationRoutingMetadata struct",
		"ServerNotificationRoutingByMethod",
		"func DecodeServerNotificationPayload(method string, params json.RawMessage) (any, error)",
		"case \"item/plan/delta\":",
		"case \"thread/realtime/item/started\":",
		"case \"thread/realtime/item/transcript/delta\":",
		"case \"thread/realtime/item/completed\":",
		"var payload PlanDeltaNotification",
		"type RoutingLifecycleMetadata struct",
		"RoutingLifecycleByStartMethod",
		"RoutingKind: \"routed\"",
		"IdentityName: \"threadId\"",
		"\"command/exec\"",
		"ResourceDomain: \"commandExec\"",
		"WireIdentitySource: \"processId\"",
		"CleanupTriggers: []LifecycleTriggerMetadata",
		"Kind: \"jsonRpcResponse\"",
		"Method: \"command/exec\"",
		"\"process/spawn\"",
		"ResourceDomain: \"process\"",
		"Method: \"process/exited\"",
		"\"fs/watch\"",
		"ResourceDomain: \"fs\"",
		"Method: \"fs/unwatch\"",
		"NotificationOptOutDependencies: []string{\"fs/changed\"}",
	} {
		if !strings.Contains(serverNotifications, required) {
			t.Fatalf("server_notification_metadata.go missing %q", required)
		}
	}

	serverRequests := readGeneratedFile(t, out, "server_request_metadata.go")
	for _, required := range []string{
		"type ServerRequestMetadata struct",
		"\"attestation/generate\"",
		"Experimental: false",
	} {
		if !strings.Contains(serverRequests, required) {
			t.Fatalf("server_request_metadata.go missing %q", required)
		}
	}

	handlers := readGeneratedFile(t, rootOut, "handlers_generated.go")
	if !strings.Contains(handlers, "HandleAttestationGenerate") {
		t.Fatal("handlers_generated.go missing attestation handler metadata")
	}
	for _, required := range []string{
		"type generatedServerHandlerMetadataRow struct",
		"var generatedServerHandlerMetadata = []generatedServerHandlerMetadataRow",
	} {
		if !strings.Contains(handlers, required) {
			t.Fatalf("handlers_generated.go missing %q", required)
		}
	}
	for _, forbidden := range []string{
		"protocol.ApplyPatchApprovalParams",
		"protocol.ExecCommandApprovalParams",
		"type GeneratedServerHandlerMetadata struct",
	} {
		if strings.Contains(handlers, forbidden) {
			t.Fatalf("handlers_generated.go leaked compatibility-only protocol type %q", forbidden)
		}
	}

}

func TestStableModeRejectsExperimentalMethodsAndFields(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	if err := validateModeGating("stable", manifest); err != nil {
		t.Fatal(err)
	}
	mutated := *manifest
	mutated.Stable.ClientRequests = append(mutated.Stable.ClientRequests, ClientRequestEntry{
		Direction:     "clientToServer",
		Method:        "thread/realtime/start",
		SDKVisibility: "public",
		Experimental:  []byte(`{"reason":"synthetic"}`),
	})
	err = validateModeGating("stable", &mutated)
	if err == nil || !strings.Contains(err.Error(), "experimental-only method") {
		t.Fatalf("err = %v, want stable experimental-only method rejection", err)
	}

	mutated = *manifest
	mutated.Stable.ServerRequests = append(mutated.Stable.ServerRequests, ServerRequestEntry{
		Direction:     "serverToClient",
		Method:        "synthetic/experimentalServerRequest",
		SDKVisibility: "public",
		Experimental:  []byte(`{"reason":"synthetic"}`),
	})
	err = validateModeGating("stable", &mutated)
	if err == nil || !strings.Contains(err.Error(), "stable server request includes method-level experimental-only method") {
		t.Fatalf("err = %v, want stable server experimental-only method rejection", err)
	}

	metadata := renderMetadata(manifest)
	for _, required := range []string{
		"FieldPath: \"allow_provider_model_fallback\"",
		"Reason: \"thread/start.allowProviderModelFallback\"",
	} {
		if !strings.Contains(metadata, required) {
			t.Fatalf("metadata missing stable experimental field gate %q", required)
		}
	}
}

func TestStableModeRejectsExperimentalSchemaRoot(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	experimental, err := LoadSchemaBundle("schema-experimental")
	if err != nil {
		t.Fatal(err)
	}
	err = validateModeSubset("stable", manifest, experimental, experimental)
	if err == nil || !strings.Contains(err.Error(), "strict subset") {
		t.Fatalf("err = %v, want stable schema strict subset rejection", err)
	}
}

func TestStableModeValidatesStableSchemaAgainstCanonicalManifest(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	stable, err := LoadSchemaBundle(filepath.Join("..", "..", "..", "..", "codex-rs", "app-server-protocol", "schema"))
	if err != nil {
		t.Fatal(err)
	}
	experimental, err := LoadSchemaBundle("schema-experimental")
	if err != nil {
		t.Fatal(err)
	}
	if err := validateModeSubset("stable", manifest, stable, experimental); err != nil {
		t.Fatal(err)
	}

	mutated := *manifest
	mutatedStable := manifest.Stable
	removedMethod := mutatedStable.ClientRequests[0].Method
	mutatedStable.ClientRequests = filterClientRequests(append([]ClientRequestEntry(nil), mutatedStable.ClientRequests...), removedMethod)
	mutated.Stable = mutatedStable
	err = validateModeSubset("stable", &mutated, stable, experimental)
	if err == nil || !strings.Contains(err.Error(), `schema ClientRequest method "`+removedMethod+`" missing from manifest`) {
		t.Fatalf("err = %v, want stable schema vs stable manifest drift rejection", err)
	}

	mutated = *manifest
	mutatedExperimental := manifest.Experimental
	mutatedExperimental.ServerNotifications = filterNotifications(mutatedExperimental.ServerNotifications, "process/outputDelta")
	mutated.Experimental = mutatedExperimental
	err = validateModeSubset("stable", &mutated, stable, experimental)
	if err == nil || !strings.Contains(err.Error(), `schema ServerNotification method "process/outputDelta" missing from manifest`) {
		t.Fatalf("err = %v, want stable schema coverage drift rejection", err)
	}

	metadata := renderServerNotificationMetadata(manifest, nil)
	processExited := generatedExcerpt(metadata, `"process/exited"`)
	if !strings.Contains(processExited, "Experimental: false") {
		t.Fatalf("process/exited metadata = %s, want stable schema notification", processExited)
	}
	eventStream := generatedExcerpt(metadata, `"mcpServer/event/stream/notification"`)
	if !strings.Contains(eventStream, "Experimental: true") {
		t.Fatalf("event stream metadata = %s, want experimental notification", eventStream)
	}
}

func TestSchemaInventoryCoversManifestAllDirections(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	schema, err := LoadSchemaBundle("schema-experimental")
	if err != nil {
		t.Fatal(err)
	}
	if err := validateProtocolSchemaManifestMode("experimental", manifest.Experimental, schema); err != nil {
		t.Fatal(err)
	}
	inventory, err := extractProtocolSchemaInventory(schema)
	if err != nil {
		t.Fatal(err)
	}
	for _, required := range []struct {
		methods map[string]protocolSchemaVariant
		method  string
	}{
		{inventory.ClientRequests, "thread/start"},
		{inventory.ServerRequests, "item/tool/call"},
		{inventory.ServerNotifications, "account/updated"},
		{inventory.ClientNotifications, "initialized"},
	} {
		if _, ok := required.methods[required.method]; !ok {
			t.Fatalf("schema inventory missing %q", required.method)
		}
	}
}

func TestSchemaInventoryRejectsManifestDrift(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	schema, err := LoadSchemaBundle("schema-experimental")
	if err != nil {
		t.Fatal(err)
	}
	mutated := manifest.Experimental
	mutated.ClientRequests = filterClientRequests(mutated.ClientRequests, "thread/start")
	err = validateProtocolSchemaManifestMode("experimental", mutated, schema)
	if err == nil || !strings.Contains(err.Error(), `schema ClientRequest method "thread/start" missing from manifest`) {
		t.Fatalf("err = %v, want schema-backed drift rejection", err)
	}
}

func TestManifestSchemaRefsAreFailClosed(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	schema, err := LoadSchemaBundle("schema-experimental")
	if err != nil {
		t.Fatal(err)
	}
	if err := validateManifestSchemaRefs("experimental", manifest.Experimental, schema); err != nil {
		t.Fatal(err)
	}

	mutated := manifest.Experimental
	mutated.ClientRequests = replaceClientRequest(mutated.ClientRequests, "thread/start", func(entry ClientRequestEntry) ClientRequestEntry {
		entry.ResponseSchemaRef = "#/definitions/DefinitelyMissingResponse"
		return entry
	})
	err = validateManifestSchemaRefs("experimental", mutated, schema)
	if err == nil || !strings.Contains(err.Error(), "responseSchemaRef") || !strings.Contains(err.Error(), "DefinitelyMissingResponse") {
		t.Fatalf("err = %v, want missing responseSchemaRef rejection", err)
	}

	mutated = manifest.Experimental
	mutated.ClientRequests = replaceClientRequest(mutated.ClientRequests, "thread/start", func(entry ClientRequestEntry) ClientRequestEntry {
		marker := "crate::protocol::manual_payload_conversion"
		entry.ManualPayloadConversion = &marker
		return entry
	})
	err = validateManifestSchemaRefs("experimental", mutated, schema)
	if err == nil || !strings.Contains(err.Error(), "manualPayloadConversion") {
		t.Fatalf("err = %v, want unsupported manualPayloadConversion rejection", err)
	}
}

func TestMethodMetadataPreservesManifestProtocolRefs(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}

	metadata := renderMetadata(manifest)
	threadStart := generatedExcerpt(metadata, `"thread/start"`)
	for _, required := range []string{
		`ParamsType: "ThreadStartParams"`,
		`ParamsSchemaRef: "#/definitions/ThreadStartParams"`,
		`ResponseType: "ThreadStartResponse"`,
		`ResponseSchemaRef: "#/definitions/ThreadStartResponse"`,
		`InspectParams: true`,
		`ManualPayloadConversion: ""`,
	} {
		if !strings.Contains(threadStart, required) {
			t.Fatalf("thread/start metadata = %s, missing %q", threadStart, required)
		}
	}

	configValueWrite := generatedExcerpt(metadata, `"config/value/write"`)
	if !strings.Contains(configValueWrite, `ManualPayloadConversion: "manual response payload conversion"`) {
		t.Fatalf("config/value/write metadata = %s, missing manualPayloadConversion marker", configValueWrite)
	}

	turnStart := generatedExcerpt(metadata, `"turn/start"`)
	for _, required := range []string{
		`BoundedModelContextFields: []BoundedModelContextFieldMetadata`,
		`FieldPath: "additional_context.*.value"`,
		`LimitProfile: "additionalContextValueBytes"`,
	} {
		if !strings.Contains(turnStart, required) {
			t.Fatalf("turn/start metadata = %s, missing %q", turnStart, required)
		}
	}
}

func TestServerMetadataPreservesManifestProtocolRefs(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	serverRequests := renderServerRequestMetadata(manifest)
	elicitation := generatedExcerpt(serverRequests, `"mcpServer/elicitation/request"`)
	for _, required := range []string{
		`ParamsType: "McpServerElicitationRequestParams"`,
		`ParamsSchemaRef: "#/definitions/McpServerElicitationRequestParams"`,
		`ResponseType: "McpServerElicitationRequestResponse"`,
		`ResponseSchemaRef: "#/definitions/McpServerElicitationRequestResponse"`,
		`ManualPayloadConversion: ""`,
	} {
		if !strings.Contains(elicitation, required) {
			t.Fatalf("mcpServer/elicitation/request metadata = %s, missing %q", elicitation, required)
		}
	}

	notifications := renderServerNotificationMetadata(manifest, nil)
	threadStarted := generatedExcerpt(notifications, `"thread/started"`)
	for _, required := range []string{
		`PayloadType: "ThreadStartedNotification"`,
		`PayloadSchemaRef: "#/definitions/ThreadStartedNotification"`,
		`ManualPayloadConversion: ""`,
	} {
		if !strings.Contains(threadStarted, required) {
			t.Fatalf("thread/started metadata = %s, missing %q", threadStarted, required)
		}
	}
}

func TestSchemaSufficientProofIsRequired(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	mutated := manifest.Experimental
	mutated.SerdeShapes = append([]SerdeShape(nil), mutated.SerdeShapes...)
	for index := range mutated.SerdeShapes {
		if mutated.SerdeShapes[index].MetadataStatus == "schemaSufficient" {
			mutated.SerdeShapes[index].SchemaSufficientProof = nil
			err = validateSerdeShapeProofs("experimental", mutated)
			if err == nil || !strings.Contains(err.Error(), "without schemaSufficientProof") {
				t.Fatalf("err = %v, want missing schemaSufficientProof rejection", err)
			}
			return
		}
	}
	t.Fatal("test manifest has no schemaSufficient serde shape")
}

func TestReachableSerdeShapeCoverageIsRequired(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	schema, err := LoadSchemaBundle("schema-experimental")
	if err != nil {
		t.Fatal(err)
	}
	mutated := manifest.Experimental
	mutated.SerdeShapes = filterSerdeShapes(mutated.SerdeShapes, "AppScreenshot")
	err = validateReachableSerdeShapeCoverage("experimental", mutated, schema)
	if err == nil || !strings.Contains(err.Error(), "AppScreenshot") {
		t.Fatalf("err = %v, want missing reachable AppScreenshot serde shape rejection", err)
	}
}

func TestSchemaExcludedCompatibilityTypesDoNotRequireSchemaDefinitions(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	schema, err := LoadSchemaBundle("schema-experimental")
	if err != nil {
		t.Fatal(err)
	}
	var entry *ClientRequestEntry
	for index := range manifest.Experimental.ClientRequests {
		if manifest.Experimental.ClientRequests[index].Method == "getConversationSummary" {
			entry = &manifest.Experimental.ClientRequests[index]
			break
		}
	}
	if entry == nil {
		t.Fatal("getConversationSummary should be in manifest")
	}
	if entry.SchemaExcludedReason == "" {
		t.Fatal("getConversationSummary should record why v1 schemas are excluded")
	}
	if entry.ParamsSchemaRef != "" || entry.ResponseSchemaRef != "" {
		t.Fatalf("schema refs = (%q, %q), want excluded refs", entry.ParamsSchemaRef, entry.ResponseSchemaRef)
	}
	if _, err := reachableSchemaDefinitions(manifest.Experimental, schema); err != nil {
		t.Fatalf("reachable schema definitions rejected excluded v1 compatibility schemas: %v", err)
	}
}

func TestUnknownCustomSerdeHookIsRejected(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	mutated := manifest.Experimental
	mutated.SerdeShapes = append([]SerdeShape(nil), mutated.SerdeShapes...)
	mutated.SerdeShapes[0].Fields = append([]SerdeField(nil), mutated.SerdeShapes[0].Fields...)
	mutated.SerdeShapes[0].Fields = append(mutated.SerdeShapes[0].Fields, SerdeField{
		WireName:  "custom",
		RustField: "custom",
		Shape: SerdeFieldShape{
			CustomDeserialize: "crate::unsupported::deserialize_custom",
		},
	})
	err = validateCustomSerdeHooks("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "unsupported customDeserialize hook") {
		t.Fatalf("err = %v, want unsupported customDeserialize hook rejection", err)
	}
}

func TestUnknownSkipSerializingIfIsRejected(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	mutated := manifest.Experimental
	mutated.SerdeShapes = append([]SerdeShape(nil), mutated.SerdeShapes...)
	mutated.SerdeShapes[0].Fields = append([]SerdeField(nil), mutated.SerdeShapes[0].Fields...)
	mutated.SerdeShapes[0].Fields = append(mutated.SerdeShapes[0].Fields, SerdeField{
		WireName:  "custom",
		RustField: "custom",
		Shape: SerdeFieldShape{
			SkipSerializingIf: "crate::unsupported::skip_custom",
		},
	})
	err = validateCustomSerdeHooks("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "unsupported skipSerializingIf predicate") {
		t.Fatalf("err = %v, want unsupported skipSerializingIf rejection", err)
	}
}

func TestRequestSerializationScopeConditionsAreFailClosed(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	mutated := manifest.Experimental
	mutated.ClientRequests = replaceClientRequest(mutated.ClientRequests, "thread/resume", func(entry ClientRequestEntry) ClientRequestEntry {
		entry.RequestSerializationScopes = append([]RequestSerializationScope(nil), entry.RequestSerializationScopes...)
		entry.RequestSerializationScopes[0].Condition = []byte(`{"unknown":"thread_id"}`)
		return entry
	})
	err = validateRequestSerializationScopes("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "unknown request serialization condition") {
		t.Fatalf("err = %v, want unknown condition rejection", err)
	}

	mutated = manifest.Experimental
	mutated.ClientRequests = replaceClientRequest(mutated.ClientRequests, "thread/resume", func(entry ClientRequestEntry) ClientRequestEntry {
		entry.RequestSerializationScopes = append([]RequestSerializationScope(nil), entry.RequestSerializationScopes...)
		entry.RequestSerializationScopes[0].Condition = []byte(`{"stringNonEmpty":"thread_id"}`)
		entry.RequestSerializationScopes[1].Condition = []byte(`{"fieldPresent":"thread_id"}`)
		return entry
	})
	err = validateRequestSerializationScopes("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "overlapping request serialization scope condition") {
		t.Fatalf("err = %v, want overlapping condition rejection", err)
	}
}

func TestManifestDigestMetadataIsFailClosed(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}

	mutated := manifest.Experimental
	mutated.Digests = copyDigestMap(mutated.Digests)
	delete(mutated.Digests, "protocolDigest")
	err = validateManifestDigests("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "protocolDigest") {
		t.Fatalf("err = %v, want missing protocolDigest rejection", err)
	}

	mutated = manifest.Experimental
	mutated.Digests = copyDigestMap(mutated.Digests)
	mutated.Digests["schemaDigest"] = ""
	err = validateManifestDigests("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "schemaDigest") {
		t.Fatalf("err = %v, want empty schemaDigest rejection", err)
	}
}

func TestManifestSchemaVersionIsFailClosed(t *testing.T) {
	data, err := os.ReadFile(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	tests := []struct {
		name   string
		mutate func(map[string]any)
	}{
		{name: "missing", mutate: func(manifest map[string]any) { delete(manifest, "manifestSchemaVersion") }},
		{name: "zero", mutate: func(manifest map[string]any) { manifest["manifestSchemaVersion"] = 0 }},
		{name: "future", mutate: func(manifest map[string]any) { manifest["manifestSchemaVersion"] = 2 }},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var manifest map[string]any
			if err := json.Unmarshal(data, &manifest); err != nil {
				t.Fatal(err)
			}
			tt.mutate(manifest)
			mutated, err := json.Marshal(manifest)
			if err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(t.TempDir(), "manifest.json")
			if err := os.WriteFile(path, mutated, 0o600); err != nil {
				t.Fatal(err)
			}
			_, err = LoadManifest(path)
			if err == nil || !strings.Contains(err.Error(), "manifestSchemaVersion") {
				t.Fatalf("err = %v, want manifestSchemaVersion rejection", err)
			}
		})
	}
}

func TestManifestV1SemanticMetadataIsFailClosed(t *testing.T) {
	data, err := os.ReadFile(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	tests := []struct {
		name    string
		wantErr string
		mutate  func(map[string]any)
	}{
		{
			name:    "protocol mode",
			wantErr: "protocolMode",
			mutate: func(manifest map[string]any) {
				manifest["experimental"].(map[string]any)["protocolMode"] = "future"
			},
		},
		{
			name:    "SDK visibility",
			wantErr: "sdkVisibility",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				mode["clientRequests"].([]any)[0].(map[string]any)["sdkVisibility"] = "future"
			},
		},
		{
			name:    "serde shape requirement",
			wantErr: "serdeShapeRequirement",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				mode["clientRequests"].([]any)[0].(map[string]any)["serdeShapeRequirement"] = "future"
			},
		},
		{
			name:    "retry policy",
			wantErr: "retry",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				mode["clientRequests"].([]any)[0].(map[string]any)["retry"] = "retryAfterWrite"
			},
		},
		{
			name:    "empty exception review",
			wantErr: "exception",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				mode["clientRequests"].([]any)[0].(map[string]any)["exception"] = map[string]any{}
			},
		},
		{
			name:    "incomplete experimental marker",
			wantErr: "experimental",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				mode["clientRequests"].([]any)[0].(map[string]any)["experimental"] = map[string]any{"reason": "future"}
			},
		},
		{
			name:    "incomplete experimental discriminator",
			wantErr: "discriminator",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				for _, collection := range []string{"clientRequests", "serverRequests", "serverNotifications", "clientNotifications"} {
					for _, rawEntry := range mode[collection].([]any) {
						fields := rawEntry.(map[string]any)["experimentalFields"].([]any)
						if len(fields) == 0 {
							continue
						}
						fields[0].(map[string]any)["discriminator"] = map[string]any{}
						return
					}
				}
				t.Fatal("canonical manifest has no experimental field")
			},
		},
		{
			name:    "unknown serde presence",
			wantErr: "presence",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				shapes := mode["serdeShapes"].([]any)
				for _, rawShape := range shapes {
					fields := rawShape.(map[string]any)["fields"].([]any)
					if len(fields) == 0 {
						continue
					}
					fields[0].(map[string]any)["shape"].(map[string]any)["presence"] = "future"
					return
				}
				t.Fatal("canonical manifest has no serde field")
			},
		},
		{
			name:    "incomplete default provider",
			wantErr: "provider",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				shapes := mode["serdeShapes"].([]any)
				for _, rawShape := range shapes {
					for _, rawField := range rawShape.(map[string]any)["fields"].([]any) {
						shape := rawField.(map[string]any)["shape"].(map[string]any)
						if shape["default"] == nil {
							continue
						}
						shape["default"].(map[string]any)["provider"] = map[string]any{}
						return
					}
				}
				t.Fatal("canonical manifest has no serde default")
			},
		},
		{
			name:    "manual conversion mismatch",
			wantErr: "manualPayloadConversion",
			mutate: func(manifest map[string]any) {
				mode := manifest["experimental"].(map[string]any)
				entry := mode["clientRequests"].([]any)[0].(map[string]any)
				entry["serdeShapeRequirement"] = "schemaSufficient"
				entry["manualPayloadConversion"] = "manual response payload conversion"
			},
		},
		{
			name:    "zero context limit",
			wantErr: "maxAdditionalContextEntries",
			mutate: func(manifest map[string]any) {
				manifest["modelContextLimits"].(map[string]any)["maxAdditionalContextEntries"] = 0
			},
		},
		{
			name:    "negative context limit",
			wantErr: "maxAdditionalContextValueBytes",
			mutate: func(manifest map[string]any) {
				manifest["modelContextLimits"].(map[string]any)["maxAdditionalContextValueBytes"] = -1
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var manifest map[string]any
			if err := json.Unmarshal(data, &manifest); err != nil {
				t.Fatal(err)
			}
			tt.mutate(manifest)
			mutated, err := json.Marshal(manifest)
			if err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(t.TempDir(), "manifest.json")
			if err := os.WriteFile(path, mutated, 0o600); err != nil {
				t.Fatal(err)
			}
			_, err = LoadManifest(path)
			if err == nil || !strings.Contains(err.Error(), tt.wantErr) {
				t.Fatalf("err = %v, want rejection containing %q", err, tt.wantErr)
			}
		})
	}
}

func TestManifestV1RejectsUnknownNestedField(t *testing.T) {
	data, err := os.ReadFile(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	var manifest map[string]any
	if err := json.Unmarshal(data, &manifest); err != nil {
		t.Fatal(err)
	}
	experimental := manifest["experimental"].(map[string]any)
	notifications := experimental["serverNotifications"].([]any)
	notification := notifications[0].(map[string]any)
	notification["unknownV1Field"] = true
	mutated, err := json.Marshal(manifest)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "manifest.json")
	if err := os.WriteFile(path, mutated, 0o600); err != nil {
		t.Fatal(err)
	}
	_, err = LoadManifest(path)
	if err == nil || !strings.Contains(err.Error(), "unknownV1Field") {
		t.Fatalf("err = %v, want unknown nested field rejection", err)
	}
}

func TestManifestV1InformationalMetadataIsRepresented(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	if manifest.Experimental.ClientRequests[0].Variant == "" || manifest.Experimental.ServerRequests[0].Variant == "" {
		t.Fatal("request variant metadata was not decoded")
	}
	if manifest.Experimental.ServerNotifications[0].Variant == "" {
		t.Fatal("notification variant metadata was not decoded")
	}
	var sawRoutingReason bool
	var sawMissingIdentityReason bool
	for _, entry := range manifest.Experimental.ServerNotifications {
		sawRoutingReason = sawRoutingReason || entry.RoutingStrategy.Reason != ""
		sawMissingIdentityReason = sawMissingIdentityReason || entry.RoutingStrategy.MissingIdentityReason != ""
	}
	if !sawRoutingReason || !sawMissingIdentityReason {
		t.Fatal("routing reason metadata was not decoded")
	}
	var sawReviewNote bool
	for _, shape := range manifest.Experimental.SerdeShapes {
		sawReviewNote = sawReviewNote || shape.ReviewNote != nil
	}
	if !sawReviewNote {
		t.Fatal("serde shape review metadata was not decoded")
	}
}

func TestRoutingLifecycleMetadataIsFailClosed(t *testing.T) {
	manifest, err := LoadManifest(testManifestPath(t))
	if err != nil {
		t.Fatal(err)
	}
	if err := validateRoutingLifecycle("experimental", manifest.Experimental); err != nil {
		t.Fatal(err)
	}

	mutated := manifest.Experimental
	mutated.RoutingLifecycle = replaceRoutingLifecycle(mutated.RoutingLifecycle, "command/exec", func(entry RoutingLifecycle) RoutingLifecycle {
		entry.WireIdentitySource = ""
		return entry
	})
	err = validateRoutingLifecycle("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "wireIdentitySource") {
		t.Fatalf("err = %v, want missing wireIdentitySource rejection", err)
	}

	mutated = manifest.Experimental
	mutated.RoutingLifecycle = replaceRoutingLifecycle(mutated.RoutingLifecycle, "fs/watch", func(entry RoutingLifecycle) RoutingLifecycle {
		entry.CleanupTriggers = nil
		return entry
	})
	err = validateRoutingLifecycle("experimental", mutated)
	if err == nil || !strings.Contains(err.Error(), "cleanupTriggers") {
		t.Fatalf("err = %v, want missing cleanupTriggers rejection", err)
	}
}

func filterClientRequests(entries []ClientRequestEntry, method string) []ClientRequestEntry {
	out := entries[:0]
	for _, entry := range entries {
		if entry.Method != method {
			out = append(out, entry)
		}
	}
	return out
}

func filterNotifications(entries []NotificationEntry, method string) []NotificationEntry {
	out := make([]NotificationEntry, 0, len(entries))
	for _, entry := range entries {
		if entry.Method != method {
			out = append(out, entry)
		}
	}
	return out
}

func replaceClientRequest(entries []ClientRequestEntry, method string, replace func(ClientRequestEntry) ClientRequestEntry) []ClientRequestEntry {
	out := append([]ClientRequestEntry(nil), entries...)
	for index, entry := range out {
		if entry.Method == method {
			out[index] = replace(entry)
		}
	}
	return out
}

func filterSerdeShapes(entries []SerdeShape, rustType string) []SerdeShape {
	out := make([]SerdeShape, 0, len(entries))
	for _, entry := range entries {
		if entry.RustType != rustType {
			out = append(out, entry)
		}
	}
	return out
}

func copyDigestMap(in map[string]string) map[string]string {
	out := make(map[string]string, len(in))
	for key, value := range in {
		out[key] = value
	}
	return out
}

func replaceRoutingLifecycle(entries []RoutingLifecycle, startMethod string, replace func(RoutingLifecycle) RoutingLifecycle) []RoutingLifecycle {
	out := append([]RoutingLifecycle(nil), entries...)
	for index, entry := range out {
		if entry.StartMethod == startMethod {
			out[index] = replace(entry)
		}
	}
	return out
}

func generatedExcerpt(text, marker string) string {
	start := strings.Index(text, marker)
	if start < 0 {
		return ""
	}
	end := start + 900
	if end > len(text) {
		end = len(text)
	}
	return text[start:end]
}

func readGeneratedFile(t *testing.T, root, name string) string {
	t.Helper()
	data, err := os.ReadFile(filepath.Join(root, name))
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

// Upstream's AgentMessageDisplay declares a `uint8` field: it is a known format and maps to the
// Go type of the same width.
func TestUint8IntegerFormatMapsToUint8(t *testing.T) {
	if !knownIntegerFormat("uint8") {
		t.Fatal(`integer format "uint8" should be known`)
	}
	if got := integerGoType("uint8"); got != "uint8" {
		t.Fatalf(`integerGoType("uint8") = %q, want "uint8"`, got)
	}
}

// An anyOf of a $ref and inline objects distinguished by required keys (the shape of
// DynamicToolCallResponse) renders as a typed union chosen by those keys.
func TestRenderMixedRefObjectUnionSelectsVariantsByRequiredKeys(t *testing.T) {
	anyValue := true
	bundle := &SchemaBundle{Definitions: map[string]Schema{
		"Items": {
			Type:     "object",
			Required: []string{"items", "success"},
			Properties: map[string]Schema{
				"items":   {Type: "array", Items: &Schema{Type: "string"}},
				"success": {Type: "boolean"},
			},
		},
	}}
	schema := Schema{
		AnyOf: []Schema{
			{Ref: "#/definitions/Items"},
			{
				Type:     "object",
				Required: []string{"structuredContent", "success"},
				Properties: map[string]Schema{
					"structuredContent": {BooleanSchema: &anyValue},
					"success":           {Type: "boolean"},
				},
			},
			{
				Type:     "object",
				Required: []string{"errorMessage", "success"},
				Properties: map[string]Schema{
					"errorMessage": {Type: "string"},
					"success":      {Type: "boolean", Const: json.RawMessage(`false`)},
				},
			},
		},
		OneOf: []Schema{
			{Required: []string{"items"}},
			{Required: []string{"structuredContent"}},
			{Required: []string{"errorMessage"}},
		},
	}
	names := map[string]string{"Items": "Items", "Reply": "Reply"}
	rendered := mustRenderDefinitionType(t, "Reply", "Reply", schema, names, nil, nil, bundle)
	for _, required := range []string{
		"type Reply struct {",
		"\titems *Items\n",
		"\tstructuredContent *ReplyStructuredContent\n",
		"\terrorMessage *ReplyErrorMessage\n",
		"\tRawJSON json.RawMessage\n",
		"func NewReplyItems(value Items) Reply {",
		"func (v Reply) Items() (Items, bool) {",
		"func NewReplyStructuredContent(value ReplyStructuredContent) Reply {",
		"func (v Reply) StructuredContent() (ReplyStructuredContent, bool) {",
		"func NewReplyErrorMessage(value ReplyErrorMessage) Reply {",
		"func (v Reply) ErrorMessage() (ReplyErrorMessage, bool) {",
		"type ReplyStructuredContent struct {",
		"type ReplyErrorMessage struct {",
		`if raw["items"] != nil { selected++ }`,
		`if selected > 1 { return DecodeError{Field: "", Reason: "matches multiple Reply variants"} }`,
		`if !bytes.Equal(bytes.TrimSpace(raw["success"]), []byte("false")) { return DecodeError{Field: "success", Reason: "must be false"} }`,
		`if !bytes.Equal(bytes.TrimSpace(fields["success"]), []byte("false")) { return nil, DecodeError{Field: "success", Reason: "must be false"} }`,
		"*v = Reply{RawJSON: append([]byte(nil), trimmed...)}",
	} {
		if !strings.Contains(rendered, required) {
			t.Fatalf("mixed union rendering missing %q\n%s", required, rendered)
		}
	}
	// Variants chosen by a key are not also tried in order.
	if strings.Contains(rendered, "matched := json.Unmarshal(data, &value) == nil") {
		t.Fatalf("keyed variants fell back to ordered trial\n%s", rendered)
	}
	if strings.Contains(rendered, "type Reply = json.RawMessage") {
		t.Fatalf("mixed union degraded to json.RawMessage\n%s", rendered)
	}
	assertRenderedGoParses(t, rendered)
}

// An anyOf of a tagged $ref and an inline tagged object without keys of their own (the
// shape of ThreadListItem) is tried in schema order. The $ref variant is checked against
// its own branch types for the tags the later variant also knows, because the merged Go
// struct holds the conflicting field as json.RawMessage.
func TestRenderMixedRefObjectUnionProbesTagsALaterVariantKnows(t *testing.T) {
	tag := func(value string) Schema {
		return Schema{Type: "string", Enum: []json.RawMessage{json.RawMessage(`"` + value + `"`)}}
	}
	bundle := &SchemaBundle{Definitions: map[string]Schema{
		"Input": {Type: "object", Required: []string{"url"}, Properties: map[string]Schema{"url": {Type: "string"}}},
		"Item": {Type: "object", OneOf: []Schema{
			{
				Type:     "object",
				Required: []string{"type", "id", "content"},
				Properties: map[string]Schema{
					"type":    tag("user"),
					"id":      {Type: "string"},
					"content": {Type: "array", Items: &Schema{Ref: "#/definitions/Input"}},
				},
			},
			{
				Type:     "object",
				Required: []string{"type", "id"},
				Properties: map[string]Schema{
					"type":    tag("reasoning"),
					"id":      {Type: "string"},
					"content": {Type: "array", Items: &Schema{Type: "string"}},
				},
			},
		}},
	}}
	schema := Schema{AnyOf: []Schema{
		{Ref: "#/definitions/Item"},
		{
			Type: "object",
			OneOf: []Schema{{
				Type:     "object",
				Required: []string{"type", "id", "content"},
				Properties: map[string]Schema{
					"type":    tag("user"),
					"id":      {Type: "string"},
					"content": {Type: "array", Items: &Schema{Type: "object"}},
				},
			}},
			Properties: map[string]Schema{"startedAtMs": {Types: []string{"integer", "null"}, Format: "int64"}},
		},
	}}
	names := map[string]string{"Input": "Input", "Item": "Item", "ThreadListItem": "ThreadListItem"}
	rendered := mustRenderDefinitionType(t, "ThreadListItem", "v2/ThreadListItem", schema, names, nil, nil, bundle)
	for _, required := range []string{
		"\titem *Item\n",
		"\tdeferred *ThreadListItemDeferred\n",
		"func NewThreadListItemItem(value Item) ThreadListItem {",
		"func (v ThreadListItem) Deferred() (ThreadListItemDeferred, bool) {",
		"type ThreadListItemDeferred struct {",
		`if rawTag, ok := raw["type"]; ok { _ = json.Unmarshal(rawTag, &unionTagType) }`,
		"case \"user\":\n",
		"var probe []Input\n",
		"matched = matched && len(value.RawJSON) == 0\n",
		"*v = ThreadListItem{RawJSON: append([]byte(nil), trimmed...)}",
	} {
		if !strings.Contains(rendered, required) {
			t.Fatalf("ordered mixed union rendering missing %q\n%s", required, rendered)
		}
	}
	if strings.Contains(rendered, `case "reasoning":`) {
		t.Fatalf("probed a tag no later variant knows\n%s", rendered)
	}
	if strings.Contains(rendered, "selected") {
		t.Fatalf("variants without keys of their own were chosen by key\n%s", rendered)
	}
	itemTrial := strings.Index(rendered, "\t\tvar value Item\n")
	deferredTrial := strings.Index(rendered, "\t\tvar value ThreadListItemDeferred\n")
	if itemTrial < 0 || deferredTrial < 0 || itemTrial > deferredTrial {
		t.Fatalf("variants are not tried in schema order (Item at %d, deferred at %d)\n%s", itemTrial, deferredTrial, rendered)
	}
	assertRenderedGoParses(t, rendered)
}

func TestRenderMixedRefObjectUnionNamesUnlabeledInlineVariantsByIndex(t *testing.T) {
	bundle := &SchemaBundle{Definitions: map[string]Schema{
		"Plain": {Type: "object", Properties: map[string]Schema{"id": {Type: "string"}}},
	}}
	schema := Schema{AnyOf: []Schema{
		{Ref: "#/definitions/Plain"},
		{Type: "object", Properties: map[string]Schema{"id": {Type: "string"}, "extra": {Type: "string"}}},
	}}
	rendered := mustRenderDefinitionType(t, "Mixed", "Mixed", schema, map[string]string{"Plain": "Plain", "Mixed": "Mixed"}, nil, nil, bundle)
	for _, required := range []string{
		"func NewMixedPlain(value Plain) Mixed {",
		"func NewMixedVariant1(value MixedVariant1) Mixed {",
		"type MixedVariant1 struct {",
	} {
		if !strings.Contains(rendered, required) {
			t.Fatalf("mixed union rendering missing %q\n%s", required, rendered)
		}
	}
	assertRenderedGoParses(t, rendered)
}

// Unions this renderer does not cover keep the json.RawMessage fallback: inline-only
// anyOf (ResourceContent, ThreadImageReadResponse) and a $ref that names no object.
func TestRenderMixedRefObjectUnionLeavesOtherAnyOfRaw(t *testing.T) {
	inline := func(key string) Schema {
		return Schema{Type: "object", Required: []string{key}, Properties: map[string]Schema{key: {Type: "string"}}}
	}
	bundle := &SchemaBundle{Definitions: map[string]Schema{
		"Mode": {Type: "string", Enum: []json.RawMessage{json.RawMessage(`"a"`)}},
	}}
	for _, tc := range []struct {
		name   string
		schema Schema
	}{
		{name: "InlineOnly", schema: Schema{AnyOf: []Schema{inline("url"), inline("result")}}},
		{name: "ScalarRef", schema: Schema{AnyOf: []Schema{{Ref: "#/definitions/Mode"}, inline("url")}}},
		{name: "MissingRef", schema: Schema{AnyOf: []Schema{{Ref: "#/definitions/Missing"}, inline("url")}}},
	} {
		rendered := mustRenderDefinitionType(t, tc.name, tc.name, tc.schema, map[string]string{"Mode": "Mode"}, nil, nil, bundle)
		if want := "type " + tc.name + " = json.RawMessage\n"; rendered != want {
			t.Fatalf("%s rendered %q, want %q", tc.name, rendered, want)
		}
	}
}

func TestRenderMixedRefObjectUnionRejectsCollidingVariantType(t *testing.T) {
	bundle := &SchemaBundle{Definitions: map[string]Schema{
		"Items": {Type: "object", Required: []string{"items"}, Properties: map[string]Schema{"items": {Type: "array"}}},
	}}
	schema := Schema{AnyOf: []Schema{
		{Ref: "#/definitions/Items"},
		{Type: "object", Required: []string{"errorMessage"}, Properties: map[string]Schema{"errorMessage": {Type: "string"}}},
	}}
	names := map[string]string{"Items": "Items", "Reply": "Reply", "ReplyErrorMessage": "ReplyErrorMessage"}
	_, _, err := renderDefinitionType("Reply", "Reply", schema, names, nil, nil, bundle)
	if err == nil || !strings.Contains(err.Error(), "ReplyErrorMessage collides with a schema definition") {
		t.Fatalf("renderDefinitionType error = %v, want a variant type collision", err)
	}
}

func assertRenderedGoParses(t *testing.T, rendered string) {
	t.Helper()
	if _, err := format.Source([]byte("package protocol\n\n" + rendered)); err != nil {
		t.Fatalf("rendered code does not parse: %v\n%s", err, rendered)
	}
}
