package codex

import (
	"reflect"
	"testing"

	"github.com/openai/codex/sdk/go/protocol"
)

func TestThreadAndTurnOptionCoverageAgainstGeneratedParams(t *testing.T) {
	assertGeneratedParamCoverage(t, "ThreadStartOptions", reflect.TypeOf(protocol.ThreadStartParams{}), map[string]string{
		"AllowProviderModelFallback":         "ThreadStartOptions.AllowProviderModelFallback",
		"ApprovalPolicy":                     "ThreadStartOptions.ApprovalPolicy",
		"ApprovalsReviewer":                  "ThreadStartOptions.ApprovalsReviewer",
		"BaseInstructions":                   "ThreadStartOptions.BaseInstructions",
		"Config":                             "ThreadStartOptions.Config",
		"Cwd":                                "ThreadStartOptions.CWD",
		"DaybreakEnabled":                    "ThreadStartOptions.DaybreakEnabled",
		"DaybreakProgramPropagationEnrolled": "ThreadStartOptions.DaybreakProgramPropagationEnrolled",
		"DeveloperInstructions":              "ThreadStartOptions.DeveloperInstructions",
		"DisableImplicitProjectTrust":        "ThreadStartOptions.DisableImplicitProjectTrust",
		"DynamicTools":                       "ThreadStartOptions.DynamicTools",
		"Environments":                       "ThreadStartOptions.Environments",
		"Ephemeral":                          "ThreadStartOptions.Ephemeral",
		"ExperimentalRawEvents":              "ThreadStartOptions.ExperimentalRawEvents",
		"HistoryMode":                        "ThreadStartOptions.HistoryMode",
		"IsolatedDynamicTools":               "ThreadStartOptions.IsolatedDynamicTools",
		"MockExperimentalField":              "ThreadStartOptions.MockExperimentalField",
		"Model":                              "ThreadStartOptions.Model",
		"ModelProvider":                      "ThreadStartOptions.ModelProvider",
		"MultiAgentMode":                     "ThreadStartOptions.MultiAgentMode",
		"Permissions":                        "ThreadStartOptions.Permissions",
		"Personality":                        "ThreadStartOptions.Personality",
		"ProjectID":                          "ThreadStartOptions.ProjectID",
		"RuntimeWorkspaceRoots":              "ThreadStartOptions.RuntimeWorkspaceRoots",
		"Sandbox":                            "ThreadStartOptions.Sandbox",
		"SelectedCapabilityRoots":            "ThreadStartOptions.SelectedCapabilityRoots",
		"ServiceName":                        "ThreadStartOptions.ServiceName",
		"ServiceTier":                        "ThreadStartOptions.ServiceTier",
		"SessionStartSource":                 "ThreadStartOptions.SessionStartSource",
		"ThreadSource":                       "ThreadStartOptions.ThreadSource",
		"UseSearchMcp":                       "ThreadStartOptions.UseSearchMcp",
	}, nil)

	assertGeneratedParamCoverage(t, "TurnOptions", reflect.TypeOf(protocol.TurnStartParams{}), map[string]string{
		"AdditionalContext":               "TurnOptions.AdditionalContext",
		"ApprovalPolicy":                  "TurnOptions.ApprovalPolicy",
		"ApprovalsReviewer":               "TurnOptions.ApprovalsReviewer",
		"ClientUserMessageID":             "TurnOptions.ClientUserMessageID",
		"CollaborationMode":               "TurnOptions.CollaborationMode",
		"Cwd":                             "TurnOptions.CWD",
		"CyberAccessProgram":              "TurnOptions.CyberAccessProgram",
		"DisabledPluginIDs":               "TurnOptions.DisabledPluginIDs",
		"Effort":                          "TurnOptions.Effort",
		"Environments":                    "TurnOptions.Environments",
		"Model":                           "TurnOptions.Model",
		"MultiAgentMode":                  "TurnOptions.MultiAgentMode",
		"OutputSchema":                    "TurnOptions.OutputSchema",
		"ParentTurnID":                    "TurnOptions.ParentTurnID",
		"Permissions":                     "TurnOptions.Permissions",
		"Personality":                     "TurnOptions.Personality",
		"ResponsesapiClientMetadata":      "TurnOptions.ResponsesAPIClientMetadata",
		"ResponsesapiClientMetadataPatch": "TurnOptions.ResponsesAPIClientMetadataPatch",
		"RuntimeWorkspaceRoots":           "TurnOptions.RuntimeWorkspaceRoots",
		"RootTurnID":                      "TurnOptions.RootTurnID",
		"SandboxPolicy":                   "TurnOptions.SandboxPolicy",
		"ServiceTier":                     "TurnOptions.ServiceTier",
		"ServiceTierForTurn":              "TurnOptions.ServiceTierForTurn",
		"Summary":                         "TurnOptions.Summary",
		"ToolOutput":                      "TurnOptions.ToolOutput",
		"TurnTrigger":                     "TurnOptions.TurnTrigger",
	}, map[string]string{
		"Input":    "SDK-owned required argument from Thread.Run/Thread.Turn input",
		"ThreadID": "SDK-owned from Thread.ID",
	})

	assertGeneratedParamCoverage(t, "SteerOptions", reflect.TypeOf(protocol.TurnSteerParams{}), map[string]string{
		"AdditionalContext":               "SteerOptions.AdditionalContext",
		"ClientUserMessageID":             "SteerOptions.ClientUserMessageID",
		"ResponsesapiClientMetadata":      "SteerOptions.ResponsesAPIClientMetadata",
		"ResponsesapiClientMetadataPatch": "SteerOptions.ResponsesAPIClientMetadataPatch",
	}, map[string]string{
		"ExpectedTurnID": "SDK-owned from TurnHandle.ID",
		"Input":          "SDK-owned required argument from TurnHandle.Steer input",
		"ThreadID":       "SDK-owned from TurnHandle thread identity",
	})
}

func TestThreadAndTurnOptionsPreserveOptionalEmptyValues(t *testing.T) {
	daybreakEnabled := false
	threadParams := threadStartParams(ThreadStartOptions{
		DaybreakEnabled:                    &daybreakEnabled,
		DaybreakProgramPropagationEnrolled: &daybreakEnabled,
		UseSearchMcp:                       &daybreakEnabled,
	})
	daybreak, ok := threadParams.DaybreakEnabled.Value()
	if !ok || daybreak {
		t.Fatalf("daybreakEnabled = %v, %v; want explicit false", daybreak, ok)
	}
	if enrolled, ok := threadParams.DaybreakProgramPropagationEnrolled.Value(); !ok || enrolled {
		t.Fatalf("daybreakProgramPropagationEnrolled = %v, %v; want explicit false", enrolled, ok)
	}
	if searchMcp, ok := threadParams.UseSearchMcp.Value(); !ok || searchMcp {
		t.Fatalf("useSearchMcp = %v, %v; want explicit false", searchMcp, ok)
	}

	// False is the server's default for these gates, so it stays off the wire: stable
	// clients would otherwise be refused for a value that asks for nothing.
	if threadParams.DisableImplicitProjectTrust.IsSet() || threadParams.IsolatedDynamicTools.IsSet() {
		t.Fatal("unset thread start gates must remain omitted")
	}
	gated := threadStartParams(ThreadStartOptions{DisableImplicitProjectTrust: true, IsolatedDynamicTools: true})
	if trust, ok := gated.DisableImplicitProjectTrust.Value(); !ok || !trust {
		t.Fatalf("disableImplicitProjectTrust = %v, %v; want true", trust, ok)
	}
	if isolated, ok := gated.IsolatedDynamicTools.Value(); !ok || !isolated {
		t.Fatalf("isolatedDynamicTools = %v, %v; want true", isolated, ok)
	}

	if turnStartParams("thread-1", nil, TurnOptions{}).DisabledPluginIDs.IsSet() {
		t.Fatal("nil disabled plugin IDs must remain omitted")
	}
	disabledPluginIDs := []string{}
	turnParams := turnStartParams("thread-1", nil, TurnOptions{DisabledPluginIDs: disabledPluginIDs})
	disabled, ok := turnParams.DisabledPluginIDs.Value()
	if !ok || disabled == nil || len(disabled) != 0 {
		t.Fatalf("disabledPluginIds = %#v, %v; want explicit empty list", disabled, ok)
	}
}

func TestTurnLineageOptions(t *testing.T) {
	params := turnStartParams("child", nil, TurnOptions{ParentTurnID: "parent", RootTurnID: "root"})
	if parent, ok := params.ParentTurnID.Value(); !ok || parent != "parent" {
		t.Fatalf("parentTurnId = %q, %v; want parent", parent, ok)
	}
	if root, ok := params.RootTurnID.Value(); !ok || root != "root" {
		t.Fatalf("rootTurnId = %q, %v; want root", root, ok)
	}
	if empty := turnStartParams("child", nil, TurnOptions{}); empty.ParentTurnID.IsSet() || empty.RootTurnID.IsSet() {
		t.Fatal("empty lineage IDs must remain omitted")
	}
}

func TestDeferredThreadNamespaceOptionCoverageIsDocumented(t *testing.T) {
	stage5Reason := "Stage 5 method-level resource matrix owns non-first-screen thread namespace wrappers"
	assertGeneratedParamCoverage(t, "ThreadResumeOptions deferred", reflect.TypeOf(protocol.ThreadResumeParams{}), nil, map[string]string{
		"ApprovalPolicy":        stage5Reason,
		"ApprovalsReviewer":     stage5Reason,
		"BaseInstructions":      stage5Reason,
		"Config":                stage5Reason,
		"Cwd":                   stage5Reason,
		"DeveloperInstructions": stage5Reason,
		"DynamicTools":          stage5Reason,
		"ExcludeTurns":          stage5Reason,
		"History":               stage5Reason,
		"InitialTurnsPage":      stage5Reason,
		"Model":                 stage5Reason,
		"ModelProvider":         stage5Reason,
		"Path":                  stage5Reason,
		"Permissions":           stage5Reason,
		"Personality":           stage5Reason,
		"RuntimeWorkspaceRoots": stage5Reason,
		"Sandbox":               stage5Reason,
		"ServiceTier":           stage5Reason,
		"ThreadID":              stage5Reason,
		"UseSearchMcp":          stage5Reason,
	})
	assertGeneratedParamCoverage(t, "ThreadForkOptions deferred", reflect.TypeOf(protocol.ThreadForkParams{}), nil, map[string]string{
		"ApprovalPolicy":                   stage5Reason,
		"ApprovalsReviewer":                stage5Reason,
		"AttachToSource":                   "attached thread forks are raw-only via protocol.ThreadForkParams",
		"BaseInstructions":                 stage5Reason,
		"BeforeTurnID":                     stage5Reason,
		"Config":                           stage5Reason,
		"Cwd":                              stage5Reason,
		"DeveloperInstructions":            stage5Reason,
		"DeferGoalContinuation":            stage5Reason,
		"Ephemeral":                        stage5Reason,
		"ExperimentalPredictionMode":       "experimental prediction is raw-only via protocol.ThreadForkParams",
		"ExperimentalDisablePredictionMcp": "experimental prediction is raw-only via protocol.ThreadForkParams",
		"ExcludeTurns":                     stage5Reason,
		"LastTurnID":                       stage5Reason,
		"Model":                            stage5Reason,
		"ModelProvider":                    stage5Reason,
		"Path":                             stage5Reason,
		"Permissions":                      stage5Reason,
		"RuntimeWorkspaceRoots":            stage5Reason,
		"Sandbox":                          stage5Reason,
		"ServiceTier":                      stage5Reason,
		"ThreadID":                         stage5Reason,
		"ThreadSource":                     stage5Reason,
		"UseSearchMcp":                     stage5Reason,
	})
}

func assertGeneratedParamCoverage(t *testing.T, name string, paramsType reflect.Type, mappings map[string]string, omissions map[string]string) {
	t.Helper()
	for i := 0; i < paramsType.NumField(); i++ {
		field := paramsType.Field(i).Name
		if mappings[field] != "" {
			continue
		}
		if omissions[field] != "" {
			continue
		}
		t.Fatalf("%s missing mapping or omission for generated field %s", name, field)
	}
	for field, mapping := range mappings {
		if mapping == "" {
			t.Fatalf("%s has empty mapping for %s", name, field)
		}
		if _, ok := paramsType.FieldByName(field); !ok {
			t.Fatalf("%s mapping references non-generated field %s", name, field)
		}
	}
	for field, reason := range omissions {
		if reason == "" {
			t.Fatalf("%s has empty omission reason for %s", name, field)
		}
		if _, ok := paramsType.FieldByName(field); !ok {
			t.Fatalf("%s omission references non-generated field %s", name, field)
		}
	}
}
