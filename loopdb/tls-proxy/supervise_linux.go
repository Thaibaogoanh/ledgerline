package main

import "syscall"

// The kernel sends SIGKILL to the child when loopdb-tls dies, however it
// dies: loopdb is never left running without its proxy.
func childAttr() *syscall.SysProcAttr {
	return &syscall.SysProcAttr{Pdeathsig: syscall.SIGKILL}
}
