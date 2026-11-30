//go:build unix

package cmd

import (
	"fmt"
	"os"
	"syscall"
	"testing"
	"time"
)

func TestMain(m *testing.M) {
	time.Local = time.FixedZone("UTC+5", 5*60*60)
	if devNull, err := os.Open(os.DevNull); err == nil {
		os.Stdin = devNull
	}
	if ttyReachable() {
		_, _ = syscall.Setsid()
	}
	if ttyReachable() {
		fmt.Fprintln(os.Stderr, "cmd tests: /dev/tty is still reachable after setsid; refusing to run tests that could start the full-screen program")
		os.Exit(2)
	}
	os.Exit(m.Run())
}

func ttyReachable() bool {
	f, err := os.Open("/dev/tty")
	if err != nil {
		return false
	}
	_ = f.Close()
	return true
}
