package agent

import "testing"

func TestPodRootIsLockedAndMustBeTmpfsForSecrets(t *testing.T) {
	dir := t.TempDir()
	first, err := LockPodRoot(dir)
	if err != nil {
		t.Fatal(err)
	}
	if second, err := LockPodRoot(dir); err == nil {
		second.Close()
		t.Fatal("a second agent got the same pod root")
	}
	first.Close()
	again, err := LockPodRoot(dir)
	if err != nil {
		t.Fatalf("after the first let go: %v", err)
	}
	again.Close()

	if err := RequireTmpfs("/dev/shm"); err != nil {
		t.Errorf("/dev/shm: %v", err)
	}
	if err := RequireTmpfs("/proc"); err == nil {
		t.Error("/proc passed as a tmpfs")
	}
}
