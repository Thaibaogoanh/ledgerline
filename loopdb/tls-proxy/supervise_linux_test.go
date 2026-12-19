package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

// The whole binary: loopdb-tls exits with the backend's status when the
// backend dies, so the container fails and the orchestrator restarts it.
func TestBinaryFollowsItsBackend(t *testing.T) {
	bin := os.Getenv("LOOPDB_TLS_BIN") // prebuilt, where there is no Go toolchain
	if bin == "" {
		bin = filepath.Join(t.TempDir(), "loopdb-tls")
		if out, err := exec.Command("go", "build", "-o", bin, ".").CombinedOutput(); err != nil {
			t.Fatalf("go build: %v %s", err, out)
		}
	}
	cert, key := writeCert(t)
	backend := freeAddr(t)
	cmd := exec.Command(bin, "--listen", "127.0.0.1:0", "--backend", backend, "--cert", cert, "--key", key, "--", os.Args[0])
	cmd.Env = append(os.Environ(), "LOOPDB_TLS_HELPER=backend:"+backend)
	out, _ := cmd.StdoutPipe()
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { cmd.Process.Kill(); cmd.Wait() })
	line := make([]byte, 200)
	n, _ := out.Read(line)
	if !strings.Contains(string(line[:n]), "listening on") {
		t.Fatalf("did not start: %q", line[:n])
	}
	// Kill the backend (the grandchild) outright.
	pids, _ := exec.Command("pgrep", "-P", itoa(cmd.Process.Pid)).Output()
	pid := strings.Fields(string(pids))
	if len(pid) != 1 {
		t.Fatalf("children: %q", pids)
	}
	exec.Command("kill", "-9", pid[0]).Run()
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case err := <-done:
		ee, ok := err.(*exec.ExitError)
		if !ok || ee.ExitCode() != 128+9 {
			t.Fatalf("loopdb-tls exited %v, want 137", err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("loopdb-tls kept running without its backend")
	}

	// And the other way round: kill -9 loopdb-tls, the backend dies too.
	cmd2 := exec.Command(bin, "--listen", "127.0.0.1:0", "--backend", backend, "--cert", cert, "--key", key, "--", os.Args[0])
	cmd2.Env = cmd.Env
	out2, _ := cmd2.StdoutPipe()
	if err := cmd2.Start(); err != nil {
		t.Fatal(err)
	}
	n, _ = out2.Read(line)
	pids, _ = exec.Command("pgrep", "-P", itoa(cmd2.Process.Pid)).Output()
	pid = strings.Fields(string(pids))
	if len(pid) != 1 {
		t.Fatalf("children: %q", pids)
	}
	cmd2.Process.Kill()
	cmd2.Wait()
	deadline := time.Now().Add(5 * time.Second)
	for {
		if err := syscall.Kill(atoi(pid[0]), 0); err != nil {
			break // gone
		}
		if b, _ := os.ReadFile("/proc/" + pid[0] + "/stat"); strings.Contains(string(b), ") Z ") {
			break // dead, waiting for its new parent to reap it
		}
		if time.Now().After(deadline) {
			syscall.Kill(atoi(pid[0]), syscall.SIGKILL)
			t.Fatal("the backend outlived loopdb-tls")
		}
		time.Sleep(50 * time.Millisecond)
	}
}
