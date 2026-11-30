package cmd

import (
	"errors"
	"strings"
	"testing"
	"time"

	commonpb "github.com/sycophant-md/sycophant/cmd/syco/internal/proto/sycophant/common/v1"
)

func TestOneShotStreamDropExitsAndPointsAtSycoChat(t *testing.T) {
	const (
		msgID      = "msg-drop"
		preDrop    = "StreamPredropMarmot"
		otherReply = "AssistantOtherPersonNarwhal"
	)
	f, _ := newClientEnv(t)
	f.setMessageID(msgID)

	run := startChat("UserNewMessageOtter")
	first := f.nextStream(t, 5*time.Second)
	f.nextIngest(t, 5*time.Second)
	first.push(turnStateFrame(msgID, commonpb.TurnState_TURN_STATE_WORKING))
	first.push(streamTextFrames(msgID, "item-predrop", preDrop)...)

	f.appendHistory(userEntry("UserOtherPersonHeron"), assistantEntry(otherReply))
	f.setTurnState(commonpb.TurnState_TURN_STATE_FAILED)
	first.end()

	err := run.wait(t, 10*time.Second)
	if !errors.Is(err, errConnectionLost) {
		t.Fatalf("one-shot after a drop returned %v, want errConnectionLost", err)
	}
	if !strings.Contains(err.Error(), "syco chat") {
		t.Errorf("the error does not point at syco chat: %v", err)
	}
	out := run.stdout.String()
	for _, text := range []string{preDrop, otherReply} {
		if strings.Contains(out, text) {
			t.Errorf("stdout holds %q after the drop: %q", text, out)
		}
	}
}
