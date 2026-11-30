package cmd

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"slices"
	"sync"
	"testing"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	relaypb "github.com/sycophant-md/sycophant/cmd/syco/internal/proto/relay/v1"
	commonpb "github.com/sycophant-md/sycophant/cmd/syco/internal/proto/sycophant/common/v1"
)

const testAgent = "a-test"

type fakeGateway struct {
	relaypb.UnimplementedRelayGatewayServer

	addr string

	mu             sync.Mutex
	history        []*commonpb.HistoryEntry
	turnState      commonpb.TurnState
	messageID      string
	ackHold        chan struct{}
	ingestErr      error
	historyErr     error
	historyHold    chan struct{}
	channelStreams int
	open           []*fakeStream

	streamCh chan *fakeStream
	ingestCh chan struct{}

	ingests    []*commonpb.ChannelStreamIngestRequest
	responseCh chan *commonpb.ChannelStreamIngestRequest

	cancelCh  chan *commonpb.CancelTurnRequest
	cancelErr error

	takeBackCh chan *commonpb.TakeBackMessageRequest
	takeBack   string

	contextCh  chan string
	contextErr error

	receiveFails    int
	receiveReason   string
	receiveAttempts int

	receiveAgents []string
	historyAgents []string

	subAgents   []string
	subAgentLog []*commonpb.HistoryEntry
	subAgentCh  chan any

	agentsReply *commonpb.ListAgentsResponse
}

func (f *fakeGateway) ListAgents(context.Context, *commonpb.ListAgentsRequest) (*commonpb.ListAgentsResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.agentsReply == nil {
		return nil, status.Error(codes.Unimplemented, "method ListAgents not implemented")
	}
	return f.agentsReply, nil
}

func (f *fakeGateway) setAgentsReply(r *commonpb.ListAgentsResponse) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.agentsReply = r
}

func (f *fakeGateway) agentsNamed() (receives, histories []string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.receiveAgents...), append([]string(nil), f.historyAgents...)
}

type fakeStream struct {
	channelStreamID string
	frames          chan *commonpb.ChannelStreamOutbound
	entries         chan *commonpb.ChannelStreamOutbound
	endOnce         sync.Once
}

func (s *fakeStream) push(frames ...*commonpb.ChannelStreamOutbound) {
	for _, f := range frames {
		s.frames <- f
	}
}

func (s *fakeStream) end() {
	s.endOnce.Do(func() { close(s.frames) })
}

func startFakeGateway(t *testing.T) *fakeGateway {
	t.Helper()
	lis, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	f := &fakeGateway{
		addr:       lis.Addr().String(),
		turnState:  commonpb.TurnState_TURN_STATE_IDLE,
		messageID:  "msg-fresh",
		streamCh:   make(chan *fakeStream, 16),
		ingestCh:   make(chan struct{}, 16),
		responseCh: make(chan *commonpb.ChannelStreamIngestRequest, 16),
		cancelCh:   make(chan *commonpb.CancelTurnRequest, 16),
		takeBackCh: make(chan *commonpb.TakeBackMessageRequest, 16),
		contextCh:  make(chan string, 16),
		subAgentCh: make(chan any, 16),
	}
	srv := grpc.NewServer()
	relaypb.RegisterRelayGatewayServer(srv, f)
	go func() { _ = srv.Serve(lis) }()
	t.Cleanup(srv.Stop)
	return f
}

func (f *fakeGateway) setHistory(entries ...*commonpb.HistoryEntry) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.history = append([]*commonpb.HistoryEntry(nil), entries...)
}

func (f *fakeGateway) appendHistory(entries ...*commonpb.HistoryEntry) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.history = append(f.history, entries...)
}

func (f *fakeGateway) setTurnState(s commonpb.TurnState) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.turnState = s
}

func (f *fakeGateway) setMessageID(id string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.messageID = id
}

func (f *fakeGateway) holdAcks() (release func()) {
	hold := make(chan struct{})
	f.mu.Lock()
	defer f.mu.Unlock()
	f.ackHold = hold
	return func() { close(hold) }
}

func (f *fakeGateway) failIngests(err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.ingestErr = err
}

func (f *fakeGateway) failHistory(err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.historyErr = err
}

func (f *fakeGateway) holdHistory() (release func()) {
	hold := make(chan struct{})
	f.mu.Lock()
	defer f.mu.Unlock()
	f.historyHold = hold
	return func() { close(hold) }
}

func (f *fakeGateway) setTakeBack(text string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.takeBack = text
}

func (f *fakeGateway) nextTakeBack(t *testing.T, timeout time.Duration) *commonpb.TakeBackMessageRequest {
	t.Helper()
	select {
	case req := <-f.takeBackCh:
		return req
	case <-time.After(timeout):
		t.Fatalf("client sent no TakeBackMessage within %v", timeout)
		return nil
	}
}

func (f *fakeGateway) TakeBackMessage(
	_ context.Context,
	req *commonpb.TakeBackMessageRequest,
) (*commonpb.TakeBackMessageResponse, error) {
	f.mu.Lock()
	resp := &commonpb.TakeBackMessageResponse{}
	if f.takeBack != "" {
		resp.Taken, resp.Content = true, textContent(f.takeBack)
		f.takeBack = ""
	}
	f.mu.Unlock()
	f.takeBackCh <- req
	return resp, nil
}

func (f *fakeGateway) setContextErr(err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.contextErr = err
}

func (f *fakeGateway) nextContext(t *testing.T, timeout time.Duration) string {
	t.Helper()
	select {
	case kind := <-f.contextCh:
		return kind
	case <-time.After(timeout):
		t.Fatalf("client sent no ClearContext or CompactContext within %v", timeout)
		return ""
	}
}

func (f *fakeGateway) ClearContext(
	_ context.Context,
	_ *commonpb.ClearContextRequest,
) (*commonpb.ClearContextResponse, error) {
	f.mu.Lock()
	err := f.contextErr
	if err == nil {
		f.history = nil
	}
	f.mu.Unlock()
	f.contextCh <- "clear"
	if err != nil {
		return nil, err
	}
	f.sendEntry(commonpb.EntryKind_ENTRY_KIND_CLEAR)
	return &commonpb.ClearContextResponse{}, nil
}

func (f *fakeGateway) CompactContext(
	_ context.Context,
	_ *commonpb.CompactContextRequest,
) (*commonpb.CompactContextResponse, error) {
	f.mu.Lock()
	err := f.contextErr
	f.mu.Unlock()
	f.contextCh <- "compact"
	if err != nil {
		return nil, err
	}
	f.sendEntry(commonpb.EntryKind_ENTRY_KIND_COMPACT)
	return &commonpb.CompactContextResponse{}, nil
}

func (f *fakeGateway) sendEntry(kind commonpb.EntryKind) {
	frame := &commonpb.ChannelStreamOutbound{Command: &commonpb.ChannelStreamOutbound_SendMessage{
		SendMessage: &commonpb.ChannelStreamSend{Kind: kind},
	}}
	f.mu.Lock()
	defer f.mu.Unlock()
	for _, s := range f.open {
		s.entries <- frame
	}
}

func (f *fakeGateway) setSubAgents(paths ...string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.subAgents = append([]string(nil), paths...)
}

func (f *fakeGateway) setSubAgentLog(entries ...*commonpb.HistoryEntry) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.subAgentLog = append([]*commonpb.HistoryEntry(nil), entries...)
}

func (f *fakeGateway) nextSubAgentCall(t *testing.T, timeout time.Duration) any {
	t.Helper()
	select {
	case req := <-f.subAgentCh:
		return req
	case <-time.After(timeout):
		t.Fatalf("client sent no sub-agent request within %v", timeout)
		return nil
	}
}

func (f *fakeGateway) ListSubAgents(
	_ context.Context,
	req *commonpb.ListSubAgentsRequest,
) (*commonpb.ListSubAgentsResponse, error) {
	f.mu.Lock()
	paths := append([]string(nil), f.subAgents...)
	f.mu.Unlock()
	f.subAgentCh <- req
	return &commonpb.ListSubAgentsResponse{Paths: paths}, nil
}

func (f *fakeGateway) ReadSubAgentLog(
	_ context.Context,
	req *commonpb.ReadSubAgentLogRequest,
) (*commonpb.GetConversationHistoryResponse, error) {
	f.mu.Lock()
	entries := append([]*commonpb.HistoryEntry(nil), f.subAgentLog...)
	f.mu.Unlock()
	f.subAgentCh <- req
	return &commonpb.GetConversationHistoryResponse{Entries: entries}, nil
}

func (f *fakeGateway) MessageSubAgent(
	_ context.Context,
	req *commonpb.MessageSubAgentRequest,
) (*commonpb.MessageSubAgentResponse, error) {
	f.subAgentCh <- req
	return &commonpb.MessageSubAgentResponse{}, nil
}

func (f *fakeGateway) StopSubAgent(
	_ context.Context,
	req *commonpb.StopSubAgentRequest,
) (*commonpb.StopSubAgentResponse, error) {
	f.subAgentCh <- req
	return &commonpb.StopSubAgentResponse{}, nil
}

func (f *fakeGateway) nextStream(t *testing.T, timeout time.Duration) *fakeStream {
	t.Helper()
	select {
	case s := <-f.streamCh:
		return s
	case <-time.After(timeout):
		t.Fatalf("client opened no ChannelStreamReceive within %v", timeout)
		return nil
	}
}

func (f *fakeGateway) nextIngest(t *testing.T, timeout time.Duration) {
	t.Helper()
	select {
	case <-f.ingestCh:
	case <-time.After(timeout):
		t.Fatalf("client sent no ChannelStreamIngest within %v", timeout)
	}
}

func (f *fakeGateway) ingestLog() []*commonpb.ChannelStreamIngestRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]*commonpb.ChannelStreamIngestRequest(nil), f.ingests...)
}

func (f *fakeGateway) nextResponse(t *testing.T, timeout time.Duration) *commonpb.ChannelStreamIngestRequest {
	t.Helper()
	select {
	case req := <-f.responseCh:
		return req
	case <-time.After(timeout):
		t.Fatalf("client sent no ClientResponse within %v", timeout)
		return nil
	}
}

func (f *fakeGateway) noResponse(t *testing.T, d time.Duration) {
	t.Helper()
	select {
	case req := <-f.responseCh:
		t.Fatalf("client sent an unexpected ClientResponse: %v", req.GetClientResponse())
	case <-time.After(d):
	}
}

func (f *fakeGateway) setCancelErr(err error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.cancelErr = err
}

func (f *fakeGateway) noCancel(t *testing.T, d time.Duration) {
	t.Helper()
	select {
	case req := <-f.cancelCh:
		t.Fatalf("client sent an unexpected CancelTurn: %v", req)
	case <-time.After(d):
	}
}

func (f *fakeGateway) noTakeBack(t *testing.T, d time.Duration) {
	t.Helper()
	select {
	case <-f.takeBackCh:
		t.Fatalf("client sent a TakeBackMessage within %v", d)
	case <-time.After(d):
	}
}

func (f *fakeGateway) CancelTurn(
	_ context.Context,
	req *commonpb.CancelTurnRequest,
) (*commonpb.CancelTurnResponse, error) {
	f.mu.Lock()
	err := f.cancelErr
	f.mu.Unlock()
	f.cancelCh <- req
	if err != nil {
		return nil, err
	}
	return &commonpb.CancelTurnResponse{Cancelled: true}, nil
}

func (f *fakeGateway) failReceives(n int, reason string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.receiveFails = n
	f.receiveReason = reason
}

func (f *fakeGateway) attempts() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.receiveAttempts
}

func (f *fakeGateway) ChannelStreamReceive(
	req *commonpb.ChannelStreamReceiveRequest,
	stream grpc.ServerStreamingServer[commonpb.ChannelStreamOutbound],
) error {
	f.mu.Lock()
	f.receiveAttempts++
	f.receiveAgents = append(f.receiveAgents, req.GetAgent())
	if f.receiveFails > 0 {
		f.receiveFails--
		reason := f.receiveReason
		f.mu.Unlock()
		return status.Error(codes.Unavailable, reason)
	}
	f.channelStreams++
	s := &fakeStream{
		channelStreamID: fmt.Sprintf("chan-%d", f.channelStreams),
		frames:          make(chan *commonpb.ChannelStreamOutbound, 64),
		entries:         make(chan *commonpb.ChannelStreamOutbound, 16),
	}
	f.open = append(f.open, s)
	f.mu.Unlock()
	defer func() {
		f.mu.Lock()
		defer f.mu.Unlock()
		f.open = slices.DeleteFunc(f.open, func(o *fakeStream) bool { return o == s })
	}()

	ack := &commonpb.ChannelStreamOutbound{
		Command: &commonpb.ChannelStreamOutbound_Ack{Ack: &commonpb.ChannelStreamAck{ChannelStreamId: s.channelStreamID}},
	}
	if err := stream.Send(ack); err != nil {
		return err
	}
	f.streamCh <- s
	for {
		select {
		case <-stream.Context().Done():
			return nil
		case frame, ok := <-s.frames:
			if !ok {
				return nil
			}
			if err := stream.Send(frame); err != nil {
				return err
			}
		case frame := <-s.entries:
			if err := stream.Send(frame); err != nil {
				return err
			}
		}
	}
}

func (f *fakeGateway) ChannelStreamIngest(
	_ context.Context,
	req *commonpb.ChannelStreamIngestRequest,
) (*commonpb.ChannelStreamIngestAck, error) {
	f.mu.Lock()
	f.ingests = append(f.ingests, req)
	if req.GetClientResponse() != nil {
		f.mu.Unlock()
		f.responseCh <- req
		return &commonpb.ChannelStreamIngestAck{ChannelStreamId: req.GetChannelStreamId()}, nil
	}
	if req.GetUserMessage() != nil {
		if err := f.ingestErr; err != nil {
			f.mu.Unlock()
			f.ingestCh <- struct{}{}
			return nil, err
		}
		f.history = append(f.history, &commonpb.HistoryEntry{
			Message: &commonpb.Message{Role: "user", Content: req.GetUserMessage().GetContent()},
		})
	}
	id, hold := f.messageID, f.ackHold
	f.mu.Unlock()
	f.ingestCh <- struct{}{}
	if hold != nil {
		<-hold
	}
	return &commonpb.ChannelStreamIngestAck{ChannelStreamId: req.GetChannelStreamId(), MessageId: id}, nil
}

func (f *fakeGateway) GetConversationHistory(
	_ context.Context,
	req *commonpb.GetConversationHistoryRequest,
) (*commonpb.GetConversationHistoryResponse, error) {
	f.mu.Lock()
	hold := f.historyHold
	f.mu.Unlock()
	if hold != nil {
		<-hold
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	f.historyAgents = append(f.historyAgents, req.GetAgent())
	if f.historyErr != nil {
		return nil, f.historyErr
	}
	out := make([]*commonpb.HistoryEntry, len(f.history))
	copy(out, f.history)
	return &commonpb.GetConversationHistoryResponse{Entries: out}, nil
}

func (f *fakeGateway) GetTurnState(
	_ context.Context,
	_ *commonpb.GetTurnStateRequest,
) (*commonpb.TurnStateEvent, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return &commonpb.TurnStateEvent{State: f.turnState}, nil
}

func textContent(text string) []*commonpb.ContentBlock {
	return []*commonpb.ContentBlock{{Block: &commonpb.ContentBlock_Text{Text: &commonpb.TextBlock{Text: text}}}}
}

func userEntry(text string) *commonpb.HistoryEntry {
	return &commonpb.HistoryEntry{Message: &commonpb.Message{Role: "user", Content: textContent(text)}}
}

func assistantEntry(text string) *commonpb.HistoryEntry {
	return &commonpb.HistoryEntry{Message: &commonpb.Message{Role: "assistant", Content: textContent(text)}}
}

func sentBy(sender *commonpb.Sender, text string) *commonpb.HistoryEntry {
	e := userEntry(text)
	e.Sender = sender
	return e
}

func personSender(subject string) *commonpb.Sender {
	return &commonpb.Sender{From: &commonpb.Sender_Person{Person: subject}}
}

func parentAgentSender(agent string) *commonpb.Sender {
	return &commonpb.Sender{From: &commonpb.Sender_ParentAgent{ParentAgent: agent}}
}

func turnStateFrame(messageID string, state commonpb.TurnState) *commonpb.ChannelStreamOutbound {
	return &commonpb.ChannelStreamOutbound{
		Command: &commonpb.ChannelStreamOutbound_TurnState{
			TurnState: &commonpb.TurnStateEvent{State: state, MessageId: messageID},
		},
	}
}

func failedTurnFrame(messageID, reason string) *commonpb.ChannelStreamOutbound {
	f := turnStateFrame(messageID, commonpb.TurnState_TURN_STATE_FAILED)
	f.GetTurnState().Reason = reason
	return f
}

func serverRequestFrame(requestID, method, paramsJSON string) *commonpb.ChannelStreamOutbound {
	return &commonpb.ChannelStreamOutbound{
		Command: &commonpb.ChannelStreamOutbound_ServerRequest{
			ServerRequest: &commonpb.ServerRequest{RequestId: requestID, Method: method, ParamsJson: paramsJSON},
		},
	}
}

func streamTextFrames(messageID, itemID, text string) []*commonpb.ChannelStreamOutbound {
	return []*commonpb.ChannelStreamOutbound{
		streamItemFrame(messageID, itemID, func(si *commonpb.StreamItem) {
			si.Phase = &commonpb.StreamItem_Start{Start: &commonpb.ItemStart{
				Kind: &commonpb.ItemStart_Text{Text: &commonpb.TextItem{}},
			}}
		}),
		streamItemFrame(messageID, itemID, func(si *commonpb.StreamItem) {
			si.Phase = &commonpb.StreamItem_Delta{Delta: &commonpb.ItemDelta{
				Kind: &commonpb.ItemDelta_TextDelta{TextDelta: text},
			}}
		}),
		itemStopFrame(messageID, itemID, commonpb.ToolOutcome_TOOL_OUTCOME_UNSPECIFIED),
	}
}

func streamItemFrame(messageID, itemID string, phase func(*commonpb.StreamItem)) *commonpb.ChannelStreamOutbound {
	si := &commonpb.StreamItem{ItemId: itemID, MessageId: messageID}
	phase(si)
	return &commonpb.ChannelStreamOutbound{Command: &commonpb.ChannelStreamOutbound_StreamItem{StreamItem: si}}
}

func itemStopFrame(messageID, itemID string, outcome commonpb.ToolOutcome) *commonpb.ChannelStreamOutbound {
	return streamItemFrame(messageID, itemID, func(si *commonpb.StreamItem) {
		si.Phase = &commonpb.StreamItem_Stop{Stop: &commonpb.ItemStop{Outcome: outcome}}
	})
}

func toolStartFrame(messageID, itemID, name string) *commonpb.ChannelStreamOutbound {
	return streamItemFrame(messageID, itemID, func(si *commonpb.StreamItem) {
		si.Phase = &commonpb.StreamItem_Start{Start: &commonpb.ItemStart{
			Kind: &commonpb.ItemStart_ToolUse{ToolUse: &commonpb.ToolUseItem{Name: name}},
		}}
	})
}

func toolInputFrame(messageID, itemID, partial string) *commonpb.ChannelStreamOutbound {
	return streamItemFrame(messageID, itemID, func(si *commonpb.StreamItem) {
		si.Phase = &commonpb.StreamItem_Delta{Delta: &commonpb.ItemDelta{
			Kind: &commonpb.ItemDelta_ToolInputJson{ToolInputJson: partial},
		}}
	})
}

const (
	outcomeNone     = commonpb.ToolOutcome_TOOL_OUTCOME_UNSPECIFIED
	outcomeDone     = commonpb.ToolOutcome_TOOL_OUTCOME_DONE
	outcomeFailed   = commonpb.ToolOutcome_TOOL_OUTCOME_FAILED
	outcomeCanceled = commonpb.ToolOutcome_TOOL_OUTCOME_CANCELED
)

func writeToolCall(s *fakeStream, msgID, itemID, name, input string) {
	s.push(toolStartFrame(msgID, itemID, name))
	s.push(toolInputFrame(msgID, itemID, input))
	s.push(itemStopFrame(msgID, itemID, outcomeNone))
}

func toolCallEntry(id, name, inputJSON string) *commonpb.HistoryEntry {
	return &commonpb.HistoryEntry{Message: &commonpb.Message{
		Role:      "assistant",
		ToolCalls: []*commonpb.ToolCall{{Id: id, Name: name, InputJson: inputJSON}},
	}}
}

func toolResultEntry(id string) *commonpb.HistoryEntry {
	return &commonpb.HistoryEntry{Message: &commonpb.Message{
		Role:       "tool",
		Content:    textContent("result"),
		ToolCallId: &id,
	}}
}

const (
	approvalMethod = "RequestToolApproval"
	approvalTool   = "Bash"
	approvalInput  = `{"cmd":"ls /srv/ApprovalInputOcelot"}`
)

func approvalParams(t *testing.T, tool, input string) string {
	t.Helper()
	b, err := json.Marshal(map[string]string{"tool": tool, "input": input})
	if err != nil {
		t.Fatal(err)
	}
	return string(b)
}

func approvalRequest(t *testing.T, requestID string) *commonpb.ChannelStreamOutbound {
	t.Helper()
	return serverRequestFrame(requestID, approvalMethod, approvalParams(t, approvalTool, approvalInput))
}

func newClientEnv(t *testing.T) (*fakeGateway, string) {
	t.Helper()
	f := startFakeGateway(t)
	dir := t.TempDir()
	t.Setenv("SYCO_CONFIG_DIR", dir)
	t.Setenv("SYCO_PROFILE", "")
	t.Setenv("SYCO_SERVER", "")
	t.Setenv("SYCO_AGENT", "")

	cfg := fmt.Sprintf("[default]\nprofile = \"test\"\n\n[profile.test]\nserver = %q\nagent = %q\n",
		f.addr, testAgent)
	if err := os.WriteFile(filepath.Join(dir, "config.toml"), []byte(cfg), 0o644); err != nil {
		t.Fatal(err)
	}
	creds := fmt.Sprintf("[test]\ntoken = %q\n", futureToken(t, time.Now().Add(time.Hour)))
	if err := os.WriteFile(filepath.Join(dir, "credentials.toml"), []byte(creds), 0o600); err != nil {
		t.Fatal(err)
	}
	return f, dir
}

func futureToken(t *testing.T, exp time.Time) string {
	t.Helper()
	enc := base64.RawURLEncoding
	payload, err := json.Marshal(map[string]any{"sub": "tester", "exp": exp.Unix()})
	if err != nil {
		t.Fatal(err)
	}
	return enc.EncodeToString([]byte(`{"alg":"none"}`)) + "." + enc.EncodeToString(payload) + ".sig"
}

type syncBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *syncBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *syncBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

type chatRun struct {
	stdout, stderr *syncBuffer
	done           chan error
}

func startChat(args ...string) *chatRun {
	return startChatWithStdin(nil, args...)
}

func startChatWithStdin(stdin io.Reader, args ...string) *chatRun {
	r := &chatRun{stdout: &syncBuffer{}, stderr: &syncBuffer{}, done: make(chan error, 1)}
	root := Root()
	root.SetArgs(append([]string{"chat"}, args...))
	root.SetIn(stdin)
	root.SetOut(r.stdout)
	root.SetErr(r.stderr)
	go func() { r.done <- root.Execute() }()
	return r
}

func (r *chatRun) wait(t *testing.T, timeout time.Duration) error {
	t.Helper()
	select {
	case err := <-r.done:
		return err
	case <-time.After(timeout):
		t.Fatalf("chat command did not return within %v\nstdout: %q\nstderr: %q",
			timeout, r.stdout.String(), r.stderr.String())
		return nil
	}
}
