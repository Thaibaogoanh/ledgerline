package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestRunChecksItsFlags(t *testing.T) {
	if err := run(nil); err == nil || !strings.Contains(err.Error(), "--token-file is required") {
		t.Fatalf("no token file: %v", err)
	}
	empty := filepath.Join(t.TempDir(), "token")
	os.WriteFile(empty, []byte("\n"), 0o600)
	if err := run([]string{"--api", "http://127.0.0.1:6443", "--token-file", empty}); err == nil || !strings.Contains(err.Error(), "empty") {
		t.Fatalf("empty token: %v", err)
	}
	full := filepath.Join(t.TempDir(), "token")
	os.WriteFile(full, []byte("t\n"), 0o600)
	if err := run([]string{"--token-file", full, "--lease-grace", "1m", "--evict-after", "10s"}); err == nil || !strings.Contains(err.Error(), "--evict-after") {
		t.Fatalf("evict before grace: %v", err)
	}
}
