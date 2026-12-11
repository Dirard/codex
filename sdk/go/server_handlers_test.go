package codex

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
	"time"

	"github.com/openai/codex/sdk/go/internal/jsonrpc"
	"github.com/openai/codex/sdk/go/protocol"
)

func TestGeneratedMultiMethodHandlerFuncsSatisfyServerHandlers(t *testing.T) {
	handlers := ServerHandlers{
		Approvals: ApprovalsHandlerFuncs{
			ItemCommandExecutionRequestApproval: func(context.Context, protocol.CommandExecutionRequestApprovalParams) (protocol.CommandExecutionRequestApprovalResponse, error) {
				return protocol.CommandExecutionRequestApprovalResponse{}, nil
			},
			ItemFileChangeRequestApproval: func(context.Context, protocol.FileChangeRequestApprovalParams) (protocol.FileChangeRequestApprovalResponse, error) {
				return protocol.FileChangeRequestApprovalResponse{}, nil
			},
		},
	}
	if handlers.Approvals == nil {
		t.Fatal("Approvals handler should be assignable")
	}
}

func TestUnknownServerRequestHandlerReceivesRawParams(t *testing.T) {
	var got UnknownServerRequest
	handlers := ServerHandlers{
		Unknown: UnknownServerRequestFunc(func(_ context.Context, request UnknownServerRequest) (any, error) {
			got = request
			return map[string]string{"ok": "true"}, nil
		}),
	}
	result, err := handlers.DispatchServerRequest(context.Background(), "future/request", json.RawMessage(`{"value":1}`))
	if err != nil {
		t.Fatal(err)
	}
	if got.Method != "future/request" || string(got.Params) != `{"value":1}` {
		t.Fatalf("unknown request = %#v", got)
	}
	if result == nil {
		t.Fatal("unknown handler result was nil")
	}
}

func TestMcpElicitationHandlerReceivesUserVerificationRequest(t *testing.T) {
	proof, err := json.Marshal(protocol.UserVerificationProof{
		CredentialID: "credential-1",
		Signature:    "signature-1",
	})
	if err != nil {
		t.Fatal(err)
	}
	handlers := ServerHandlers{
		MCPElicitation: MCPElicitationMcpServerElicitationRequestFunc(func(_ context.Context, params protocol.McpServerElicitationRequestParams) (protocol.McpServerElicitationRequestResponse, error) {
			mode, modeSet := params.Mode.Value()
			title, titleSet := params.Title.Value()
			description, descriptionSet := params.Description.Value()
			challenge, challengeSet := params.Challenge.Value()
			if !modeSet || mode != "openai/userVerification" || !titleSet || title != "Approve" || !descriptionSet || description != "Confirm action" || !challengeSet || challenge != "challenge-1" {
				t.Fatalf("params = %#v", params)
			}
			return protocol.McpServerElicitationRequestResponse{
				Action:  protocol.McpServerElicitationActionAccept,
				Content: proof,
			}, nil
		}),
	}

	result, err := handlers.DispatchServerRequest(
		context.Background(),
		"mcpServer/elicitation/request",
		json.RawMessage(`{"threadId":"thread-1","turnId":"turn-1","serverName":"server-1","mode":"openai/userVerification","title":"Approve","description":"Confirm action","challenge":"challenge-1"}`),
	)
	if err != nil {
		t.Fatal(err)
	}
	response, ok := result.(protocol.McpServerElicitationRequestResponse)
	if !ok || response.Action != protocol.McpServerElicitationActionAccept || string(response.Content) != string(proof) {
		t.Fatalf("response = %#v", result)
	}
}

func TestSDKServerHandlerRegisteredSuccess(t *testing.T) {
	transport := newScriptedInitializedTransport(t, nil)
	client, err := NewClient(context.Background(), ClientConfig{
		Transport: transport,
		Handlers: ServerHandlers{
			Approvals: ApprovalsHandlerFuncs{
				ItemCommandExecutionRequestApproval: func(_ context.Context, params protocol.CommandExecutionRequestApprovalParams) (protocol.CommandExecutionRequestApprovalResponse, error) {
					if params.ThreadID != "thread-1" || params.TurnID != "turn-1" || params.ItemID != "item-1" {
						t.Fatalf("params = %#v", params)
					}
					return protocol.CommandExecutionRequestApprovalResponse{
						Decision: protocol.CommandExecutionApprovalDecisionAccept,
					}, nil
				},
			},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })

	requestID := protocol.IntRequestID(201)
	transport.deliverServerRequestWithID(t, requestID, "item/commandExecution/requestApproval", commandApprovalRequestParams(), nil)

	reply := waitForServerReply(t, transport, requestID)
	if reply.Error != nil {
		t.Fatalf("reply error = %#v", reply.Error)
	}
	if len(reply.Result) == 0 {
		t.Fatal("registered handler reply omitted result")
	}
}

func TestSDKServerHandlerMissingHandlerReturnsUnsupported(t *testing.T) {
	transport := newScriptedInitializedTransport(t, nil)
	client, err := NewClient(context.Background(), ClientConfig{Transport: transport})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })

	requestID := protocol.IntRequestID(202)
	transport.deliverServerRequestWithID(t, requestID, "item/commandExecution/requestApproval", commandApprovalRequestParams(), nil)

	reply := waitForServerReply(t, transport, requestID)
	if reply.Error == nil {
		t.Fatal("missing handler reply did not contain an error")
	}
	if !strings.Contains(reply.Error.Message, "codex sdk unsupported: server handler") {
		t.Fatalf("reply error = %#v", reply.Error)
	}
}

func TestSDKServerHandlerBlockedHandlerDoesNotBlockUnrelatedResponse(t *testing.T) {
	transport := newScriptedInitializedTransport(t, nil)
	transport.responses["account/usage/read"] = json.RawMessage(`{"summary":{}}`)
	started := make(chan struct{})
	release := make(chan struct{})
	client, err := NewClient(context.Background(), ClientConfig{
		Transport: transport,
		Handlers: ServerHandlers{
			Approvals: ApprovalsHandlerFuncs{
				ItemCommandExecutionRequestApproval: func(context.Context, protocol.CommandExecutionRequestApprovalParams) (protocol.CommandExecutionRequestApprovalResponse, error) {
					close(started)
					<-release
					return protocol.CommandExecutionRequestApprovalResponse{
						Decision: protocol.CommandExecutionApprovalDecisionAccept,
					}, nil
				},
			},
		},
		Limits: ClientLimits{HandlerTimeout: time.Second},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		close(release)
		_ = client.Close()
	})

	transport.deliverServerRequestWithID(t, protocol.IntRequestID(203), "item/commandExecution/requestApproval", commandApprovalRequestParams(), nil)
	<-started

	done := make(chan error, 1)
	go func() {
		_, err := client.Raw().AccountUsageRead(context.Background(), protocol.NullableGetAccountTokenUsageParams{})
		done <- err
	}()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("blocked handler prevented unrelated client response routing")
	}
}

func TestSDKServerHandlerCallbackIntoSameClientUsesNormalRequestPath(t *testing.T) {
	transport := newScriptedInitializedTransport(t, nil)
	transport.responses["account/usage/read"] = json.RawMessage(`{"summary":{}}`)
	var client *Client
	var err error
	client, err = NewClient(context.Background(), ClientConfig{
		Transport: transport,
		Handlers: ServerHandlers{
			Approvals: ApprovalsHandlerFuncs{
				ItemCommandExecutionRequestApproval: func(ctx context.Context, _ protocol.CommandExecutionRequestApprovalParams) (protocol.CommandExecutionRequestApprovalResponse, error) {
					if _, err := client.Raw().AccountUsageRead(ctx, protocol.NullableGetAccountTokenUsageParams{}); err != nil {
						return protocol.CommandExecutionRequestApprovalResponse{}, err
					}
					return protocol.CommandExecutionRequestApprovalResponse{
						Decision: protocol.CommandExecutionApprovalDecisionAccept,
					}, nil
				},
			},
		},
		Limits: ClientLimits{HandlerTimeout: time.Second},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })

	requestID := protocol.IntRequestID(204)
	transport.deliverServerRequestWithID(t, requestID, "item/commandExecution/requestApproval", commandApprovalRequestParams(), nil)

	reply := waitForServerReply(t, transport, requestID)
	if reply.Error != nil {
		t.Fatalf("reply error = %#v", reply.Error)
	}
	waitForMethod(t, transport, "account/usage/read")
}

func TestSDKServerHandlerDynamicToolResponseIsEncodedOnTransport(t *testing.T) {
	for _, tc := range []struct {
		name     string
		response protocol.DynamicToolCallResponse
		want     string
	}{
		{
			name: "content items",
			response: protocol.NewDynamicToolCallResponseContentItems(protocol.DynamicToolCallContentItems{
				ContentItems: []protocol.DynamicToolCallOutputContentItem{{TypeValue: "inputText", Text: protocol.SomeNonNull("42")}},
				Success:      true,
			}),
			want: `{"contentItems":[{"type":"inputText","text":"42"}],"success":true}`,
		},
		{
			name: "structured content",
			response: protocol.NewDynamicToolCallResponseStructuredContent(protocol.DynamicToolCallResponseStructuredContent{
				StructuredContent: json.RawMessage(`{"answer":42}`),
				Success:           true,
			}),
			want: `{"structuredContent":{"answer":42},"success":true}`,
		},
		{
			name:     "error message",
			response: protocol.NewDynamicToolCallResponseErrorMessage(protocol.DynamicToolCallResponseErrorMessage{ErrorMessage: "lookup failed"}),
			want:     `{"errorMessage":"lookup failed","success":false}`,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			transport := newScriptedInitializedTransport(t, nil)
			client, err := NewClient(context.Background(), ClientConfig{
				Transport: transport,
				Handlers: ServerHandlers{
					DynamicTools: DynamicToolsItemToolCallFunc(func(_ context.Context, params protocol.DynamicToolCallParams) (protocol.DynamicToolCallResponse, error) {
						if params.CallID != "call-1" || params.Tool != "lookup" || string(params.Arguments) != `{"q":"answer"}` {
							t.Errorf("params = %#v", params)
						}
						return tc.response, nil
					}),
				},
			})
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = client.Close() })

			requestID := protocol.IntRequestID(205)
			transport.deliverServerRequestWithID(t, requestID, "item/tool/call", json.RawMessage(`{"threadId":"thread-1","turnId":"turn-1","callId":"call-1","tool":"lookup","arguments":{"q":"answer"}}`), nil)

			reply := waitForServerReply(t, transport, requestID)
			if reply.Error != nil {
				t.Fatalf("reply error = %#v", reply.Error)
			}
			if !jsonEqual(reply.Result, json.RawMessage(tc.want)) {
				t.Fatalf("reply result = %s, want %s", reply.Result, tc.want)
			}
		})
	}
}

func (t *scriptedTransport) deliverServerRequestWithID(tb testing.TB, id protocol.RequestID, method string, params json.RawMessage, trace json.RawMessage) {
	tb.Helper()
	env := jsonrpc.Envelope{ID: &id, Method: method, Params: params, Trace: trace}
	data, err := json.Marshal(env)
	if err != nil {
		tb.Fatal(err)
	}
	t.recv <- data
}

func waitForServerReply(t *testing.T, transport *scriptedTransport, id protocol.RequestID) jsonrpc.Envelope {
	t.Helper()
	wantID := requestIDJSON(t, id)
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		for _, frame := range transport.sentFrames() {
			var env jsonrpc.Envelope
			if err := json.Unmarshal(frame, &env); err != nil {
				t.Fatal(err)
			}
			if env.ID == nil || env.Method != "" {
				continue
			}
			if requestIDJSON(t, *env.ID) == wantID {
				return env
			}
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("server reply for id %s was not sent", wantID)
	return jsonrpc.Envelope{}
}

func requestIDJSON(t *testing.T, id protocol.RequestID) string {
	t.Helper()
	data, err := json.Marshal(id)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

func commandApprovalRequestParams() json.RawMessage {
	return json.RawMessage(`{"itemId":"item-1","startedAtMs":1,"threadId":"thread-1","turnId":"turn-1"}`)
}
