package main

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"syscall"
)

func main() {
	switch os.Args[1] {
	case "run":
		run()
	case "child":
		rootfs := os.Args[2]
		child(rootfs)
	default:
		panic("Invalid command")
	}
}

func run() {
	fmt.Printf("Parent running %v as PID %d\n", os.Args[2:], os.Getpid())
	cmd := exec.Command("/proc/self/exe", append([]string{"child"}, os.Args[2:]...)...)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr

	cmd.SysProcAttr = &syscall.SysProcAttr{Cloneflags: syscall.CLONE_NEWUTS | syscall.CLONE_NEWPID | syscall.CLONE_NEWNS}

	if err := cmd.Run(); err != nil {
		panic(err)
	}
}

func cgroup() {
	cgroup := "/sys/fs/cgroup/demo-container"
	os.Mkdir(cgroup, 0755)
	if err := os.WriteFile(filepath.Join(cgroup, "pids.max"), []byte("20"), 0700); err != nil {
		panic(err)
	}
	if err := os.WriteFile(filepath.Join(cgroup, "cgroup.procs"), []byte(strconv.Itoa(os.Getpid())), 0700); err != nil {
		panic(err)
	}
}

func child(rootfs string) {
	cgroup()
	if err := syscall.Sethostname([]byte("container")); err != nil {
		panic(err)
	}
	// Make all new mounts private to avoid mount event propagation to host or from host.
	if err := syscall.Mount("", "/", "", syscall.MS_PRIVATE|syscall.MS_REC, ""); err != nil {
		panic(err)
	}
	// Bind-mount rootfs onto itself so it becomes a mount point
	if err := syscall.Mount(rootfs, rootfs, "", syscall.MS_BIND|syscall.MS_REC, ""); err != nil {
		panic(err)
	}
	oldroot := filepath.Join(rootfs, ".oldroot")
	if err := os.MkdirAll(oldroot, 0700); err != nil { // MkdirAll: don't fail if it already exists
		panic(err)
	}
	if err := syscall.PivotRoot(rootfs, filepath.Join(rootfs, ".oldroot")); err != nil {
		panic(err)
	}
	if err := syscall.Chdir("/"); err != nil {
		panic(err)
	}
	// Detach the old root so the host filesystem isn't visible inside
	if err := syscall.Unmount("/.oldroot", syscall.MNT_DETACH); err != nil {
		panic(err)
	}
	if err := syscall.Mount("proc", "/proc", "proc", 0, ""); err != nil {
		panic(err)
	}
	os.Remove("/.oldroot")

	cmd := exec.Command(os.Args[3], os.Args[4:]...)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr

	if err := cmd.Run(); err != nil {
		panic(err)
	}
	if err := syscall.Unmount("/proc", 0); err != nil {
		panic(err)
	}
}
