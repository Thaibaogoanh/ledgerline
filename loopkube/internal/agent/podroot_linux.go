package agent

import (
	"fmt"
	"os"
	"path/filepath"
	"syscall"
)

const tmpfsMagic = 0x01021994

// RequireTmpfs refuses a directory that is not on a tmpfs: secret values
// must not be written to a disk, where they would outlive the pod (and
// the machine's next owner could read them).
func RequireTmpfs(dir string) error {
	var st syscall.Statfs_t
	if err := syscall.Statfs(dir, &st); err != nil {
		return err
	}
	if st.Type != tmpfsMagic {
		return fmt.Errorf("%s is not on a tmpfs: secrets are only written to memory", dir)
	}
	return nil
}

// LockPodRoot holds an exclusive lock on dir/.lock for as long as the
// returned file stays open. An agent removes the pod directories that are
// not its containers', so two agents sharing a pod root would remove each
// other's: the second one is refused instead.
func LockPodRoot(dir string) (*os.File, error) {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, err
	}
	f, err := os.OpenFile(filepath.Join(dir, ".lock"), os.O_RDWR|os.O_CREATE, 0o600)
	if err != nil {
		return nil, err
	}
	if err := syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		f.Close()
		return nil, fmt.Errorf("pod root %s is in use by another agent: %w", dir, err)
	}
	return f, nil
}
