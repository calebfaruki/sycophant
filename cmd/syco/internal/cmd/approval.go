package cmd

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"strings"

	commonpb "github.com/sycophant-md/sycophant/cmd/syco/internal/proto/sycophant/common/v1"
)

const requestToolApprovalMethod = "RequestToolApproval"

var supportedMethods = []string{requestToolApprovalMethod}

type toolApproval struct {
	requestID string
	tool      string
	input     string
	dispatch  string
}

func (a toolApproval) prompt() string {
	tool, input := caretControls(a.tool, ""), caretControls(a.input, keepInBody)
	if a.dispatch != "" {
		return fmt.Sprintf("⚙ %s: %s wants to run with input: %s", caretControls(a.dispatch, ""), tool, input)
	}
	return fmt.Sprintf("⚙ %s wants to run with input: %s", tool, input)
}

func toolApprovalOf(sr *commonpb.ServerRequest) (toolApproval, bool) {
	if sr.GetRequestId() == "" {
		return toolApproval{}, false
	}
	var params struct {
		Tool     string `json:"tool"`
		Input    string `json:"input"`
		Dispatch string `json:"dispatch"`
	}
	_ = json.Unmarshal([]byte(sr.GetParamsJson()), &params)
	return toolApproval{
		requestID: sr.GetRequestId(),
		tool:      params.Tool,
		input:     params.Input,
		dispatch:  params.Dispatch,
	}, true
}

func approvalAnswer(channelStreamID, requestID string, approved bool) *commonpb.ChannelStreamIngestRequest {
	result, _ := json.Marshal(struct {
		Approved bool `json:"approved"`
	}{approved})
	return &commonpb.ChannelStreamIngestRequest{
		ChannelStreamId:  channelStreamID,
		SupportedMethods: supportedMethods,
		ClientResponse: &commonpb.ClientResponse{
			RequestId:  requestID,
			ResultJson: string(result),
		},
	}
}

func approvesLine(line string) bool {
	switch strings.ToLower(strings.TrimSpace(line)) {
	case "y", "yes":
		return true
	}
	return false
}

func readLines(r io.Reader) <-chan string {
	lines := make(chan string)
	go func() {
		defer close(lines)
		br := bufio.NewReader(r)
		for {
			line, err := br.ReadString('\n')
			if line != "" {
				lines <- line
			}
			if err != nil {
				return
			}
		}
	}()
	return lines
}
