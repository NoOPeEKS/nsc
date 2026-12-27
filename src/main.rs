use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process;
use std::process::Command;

use chrono::{DateTime, Local};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use nix::sys::signal::Signal;
use nix::sys::stat::{Mode, SFlag, makedev, mknod};
use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{ForkResult, fork, mkfifo, pivot_root, sethostname};
use serde::{Deserialize, Serialize};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        return Err(anyhow::anyhow!(
            "usage: nsc <cmd> <rootfs> <initcmd> [args...]"
        ));
    }

    match args[1].as_str() {
        "run" => {
            // nsc run <rootfs> <initcmd> <initcmd_args>
            let rootfs = Path::new(&args[2]);
            let cmd_name = &args[3];
            // TODO: Check what happens if no cmd args.
            let cmd_args = &args[4..];
            println!("Parent running {} as PID {}", cmd_name, process::id());
            // Just unshare the PID, that only takes effect on the next process that forks.
            // This way we keep the parent process out of the namespaces of the child.
            unshare(CloneFlags::CLONE_NEWPID)?;

            // SAFETY: We can fork() here because we're in single-threaded mode.
            match unsafe { fork() }? {
                ForkResult::Parent { child } => {
                    waitpid(child, None)?;
                }
                ForkResult::Child => {
                    // We unshare the net, mount and uts namespaces from the child so they're
                    // completely isolated from the host or the parent.
                    // TODO: Use pipes to communicate parent to child when we create virtual
                    // interfaces for internet connection.
                    unshare(
                        CloneFlags::CLONE_NEWNET
                            | CloneFlags::CLONE_NEWNS
                            | CloneFlags::CLONE_NEWUTS,
                    )?;
                    setup_container(rootfs, None)?;
                    // Replaces this process with the target command (which stays PID 1)
                    // Only returns if exec fails.
                    let err = Command::new(cmd_name).args(cmd_args).exec();
                    return Err(err.into());
                }
            }
        }
        "create" => {
            // nsc create <id> <rootfs> <command> <pidfilepath>
            let id = &args[2];
            let rootfs = &args[3];
            let command = &args[4];
            let pidfile = &args[5];

            let container_state_path = format!("/run/nsc/{id}");
            let container_state_path = Path::new(&container_state_path);
            std::fs::create_dir_all(container_state_path)?;

            let (create_shim_read, create_shim_write) = nix::unistd::pipe()?;

            match unsafe { fork() }? {
                ForkResult::Parent { child: _ } => {
                    drop(create_shim_write);
                    let mut buf: [u8; 1] = [0];
                    _ = nix::unistd::read(create_shim_read, &mut buf)?;
                    return Ok(());
                }
                ForkResult::Child => {
                    drop(create_shim_read);
                    // Detach from the caller's terminal.
                    nix::unistd::setsid()?;

                    // Redirect the process' stdin/out/err to /dev/null.
                    // TODO: Redirect stdout and stderr to /run/nsc/<id>/container.log later.
                    let dev_null = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/dev/null")?;
                    nix::unistd::dup2_stdin(&dev_null)?;
                    nix::unistd::dup2_stdout(&dev_null)?;
                    nix::unistd::dup2_stderr(&dev_null)?;

                    // Execvp into shim subcommand
                    let err = Command::new("/proc/self/exe")
                        .arg0("nsc")
                        .args([
                            "shim",
                            id,
                            rootfs,
                            command,
                            pidfile,
                            &create_shim_write.as_raw_fd().to_string(),
                        ])
                        .env_clear()
                        .exec();
                    return Err(err.into());
                }
            }
        }
        "shim" => {
            let id = &args[2];
            let rootfs = &args[3];
            let command = &args[4];
            let pidfile = Path::new(&args[5]);
            let create_shim_pipe_fd: std::os::fd::RawFd = args[6].parse()?;
            // Set child subreaper to true so any orphaned child processes reparent to the
            // shim instead of to PID 1 (systemd).
            nix::sys::prctl::set_child_subreaper(true)?;

            let container_state_path = format!("/run/nsc/{id}");
            let container_state_path = Path::new(&container_state_path);

            let fifo_path = container_state_path.join("exec.fifo");
            if !fifo_path.exists() {
                mkfifo(&fifo_path, Mode::S_IRWXU)?;
            }

            let (init_ready_read, init_ready_write) = nix::unistd::pipe()?;
            unshare(CloneFlags::CLONE_NEWPID)?;

            match unsafe { fork() }? {
                ForkResult::Parent { child } => {
                    drop(init_ready_write);
                    let mut ctr_state = ContainerState::new(
                        id,
                        pidfile.to_str().unwrap(),
                        rootfs,
                        ContainerStatus::Creating,
                    );
                    ctr_state.save()?;
                    let mut buf: [u8; 1] = [0];
                    // Read only 1 byte that signals child is ready.
                    _ = nix::unistd::read(&init_ready_read, &mut buf)?;
                    drop(init_ready_read);

                    ctr_state.update_status(ContainerStatus::Created);
                    ctr_state.save()?;

                    // Create the pid file for the future reference.
                    std::fs::write(Path::new(pidfile), child.as_raw().to_string())?;

                    // Signal to create that shim is ready to own the init and rest of processes so
                    // create can exit and shim stays as a "daemon".
                    let shim_pipe =
                        unsafe { std::os::fd::BorrowedFd::borrow_raw(create_shim_pipe_fd) };
                    nix::unistd::write(shim_pipe, &[1])?;

                    // Wait until the child finishes and update the status with stopped.
                    match waitpid(child, None)? {
                        WaitStatus::Exited(_pid, _exit_code) => {
                            ctr_state.update_status(ContainerStatus::Exited);
                            ctr_state.save()?;
                        },
                        WaitStatus::Signaled(_pid, Signal::SIGKILL, _) => {
                            ctr_state.update_status(ContainerStatus::Killed);
                            ctr_state.save()?;
                        },
                        WaitStatus::Stopped(_pid, _signal) => {
                            // Don't know what to do if stopped. Stopped only comes from signals
                            // like set to background with Ctrl+Z or similar.
                        },
                        _ => {
                            // Don't know what else to do for now.
                        }
                    }

                    ctr_state.update_status(ContainerStatus::Stopped);
                    ctr_state.save()?;
                }
                ForkResult::Child => {
                    drop(init_ready_read);
                    let write_pipe_fd = init_ready_write.as_raw_fd();

                    // Make child get it's own namespaces.
                    unshare(
                        CloneFlags::CLONE_NEWNS
                            | CloneFlags::CLONE_NEWNET
                            | CloneFlags::CLONE_NEWUTS,
                    )?;

                    nix::unistd::close(create_shim_pipe_fd)?;

                    let err = Command::new("/proc/self/exe")
                        .arg0("nsc")
                        .args([
                            "init",
                            id.as_str(),
                            rootfs.as_str(),
                            command.as_str(),
                            &fifo_path.to_string_lossy(),
                            &write_pipe_fd.to_string(),
                        ])
                        .env_clear()
                        .exec();
                    // Command will replace the current program with the command specified.
                    // Never returns unless it fails to start the new command.
                    // Now this is inside the "init" match statement and continues there.
                    return Err(err.into());
                }
            }
        }
        "init" => {
            // nsc init <id> <rootfs> <command> <fifopath> <pipe_fd>
            let id = &args[2];
            let rootfs = &args[3];
            let command = &args[4];
            let fifo_path = Path::new(&args[5]);
            let pipe_fd: std::os::fd::RawFd = args[6].parse()?;

            // Important to always open the fifo pipe before doing the pivot_root syscall, otherwise
            // it won't be accessible to us. Open pipes survive pivot_root.
            // Opening with O_RDWR avoids being a blocking operation right now, keeping the FD alive
            // across pivot_root.
            let fifo = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(fifo_path)?;

            // Mount directories and treat the container.
            setup_container(Path::new(rootfs), Some(id))?;

            // Signal to the nsc create command that invoked that we've already setup the container
            let signal: [u8; 1] = [0];
            let pipe = unsafe { std::os::fd::BorrowedFd::borrow_raw(pipe_fd) };
            nix::unistd::write(pipe, &signal)?;
            nix::unistd::close(pipe_fd)?;

            // Block waiting for `nsc start` to send the start signal.
            // We read 1 byte from the FIFO. Because nothing has written to it yet, the kernel puts
            // the container to sleep, and wakes it up when the `nsc start` signal arrives.
            let mut fifo = fifo;
            let mut start_buf: [u8; 1] = [0];
            fifo.read_exact(&mut start_buf)?;
            drop(fifo);

            let cmd_parts: Vec<&str> = command.split_whitespace().collect();
            if cmd_parts.is_empty() {
                anyhow::bail!("Command cannot be empty");
            }
            if cmd_parts.len() > 1 {
                let err = Command::new(cmd_parts[0]).args(&cmd_parts[1..]).exec();
                return Err(err.into());
            } else {
                let err = Command::new(cmd_parts[0]).exec();
                return Err(err.into());
            }
        }
        "start" => {
            // nsc start <id>
            let id = &args[2];
            let fifo_path = format!("/run/nsc/{id}/exec.fifo");
            let fifo_path = Path::new(&fifo_path);

            if !fifo_path.exists() {
                anyhow::bail!(
                    "Cannot start a container whose fifo.exec does not exist. Container was not created or does not exist"
                );
            }

            // Write 1 byte to the FIFO to wake up the init'd container.
            let mut fifo = std::fs::OpenOptions::new().write(true).open(fifo_path)?;
            fifo.write_all(&[0])?;
            let mut ctr_state = ContainerState::get_by_id(id)?;
            ctr_state.update_status(ContainerStatus::Running);
            ctr_state.save()?;

            println!("Container {id} started successfully.");
        }
        "kill" => {
            // nsc kill <id>
            // Kill uses the cgroupsv2 cgroup.kill = 1 to send SIGKILL to all the processes in the
            // cgroup and its descendants.
            let id = &args[2];
            let cgroup_path = format!("/sys/fs/cgroup/container-{id}");
            let cgroup_dir = Path::new(&cgroup_path);
            let cgroup_kill_file = cgroup_dir.join("cgroup.kill");
            if cgroup_kill_file.exists() {
                std::fs::write(&cgroup_kill_file, "1")?;
            } else {
                anyhow::bail!(
                    "Could not locate container's group.kill file. Container has not been killed."
                );
            }

            // Poll for some time to check if the cgroup pids file is empty (container killed).
            let procs_file = cgroup_dir.join("cgroup.procs");
            for _ in 0..50 {
                if let Ok(content) = std::fs::read_to_string(&procs_file) {
                    if content.trim().is_empty() {
                        break;
                    }
                } else {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            let mut state = ContainerState::get_by_id(id)?;
            state.update_status(ContainerStatus::Killed);
            state.save()?;

            println!("Container '{id}' killed.");
        }
        "remove" => {
            let id = &args[2];
            let cgroup_dir = format!("/sys/fs/cgroup/container-{id}");
            let cgroup_path = Path::new(&cgroup_dir);
            let cgroup_procs_file = cgroup_path.join("cgroup.procs");
            if let Ok(content) = std::fs::read_to_string(&cgroup_procs_file)
                && !content.trim().is_empty()
            {
                anyhow::bail!("Cannot remove a container with processes that are still running.");
            }
            std::fs::remove_dir(cgroup_dir)?;

            let state_dir = format!("/run/nsc/{id}");
            let state_dir = Path::new(&state_dir);
            if state_dir.exists() {
                std::fs::remove_dir_all(state_dir)?;
            }
            println!("Container '{id}' removed.");
        }
        _ => {}
    }

    Ok(())
}

fn setup_container(rootfs: &Path, id: Option<&str>) -> anyhow::Result<()> {
    // First create the cGroup for the container
    let cgroup = if let Some(id_str) = id {
        format!("/sys/fs/cgroup/container-{id_str}")
    } else {
        "/sys/fs/cgroup/demo-container".to_string()
    };
    let cgroup = Path::new(&cgroup);
    match std::fs::create_dir(cgroup) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => anyhow::bail!("An error occured when trying to create container cgroup."),
    }
    // Protect against fork bombs just in case.
    std::fs::write(cgroup.join("pids.max"), "20")?;
    // We use pid = 0 instead of process::id() because 0 in Linux means "the pid of the current
    // process". We could still use process::id() because even though it'd be 1, Linux translates it
    // to the real PID, but for explicitness we use 0.
    std::fs::write(cgroup.join("cgroup.procs"), "0")?;
    // After creating the cgroup for the current container process in the host filesystem, isolate
    // the cgroup namespace for the container so it can't see it.
    unshare(CloneFlags::CLONE_NEWCGROUP)?;

    // TODO: Mount cgroups read only so programs that need it are able to read them.

    // Mount the / filesystem with what you would in mount --make-rprivate to avoid mount event
    // propagation from container-to-host and host-to-container.
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_PRIVATE | MsFlags::MS_REC,
        None::<&str>,
    )?;

    // Bind mount the rootfs to make it targetable by pivot_root, as it needs new to be bind.
    mount(
        Some(rootfs),
        rootfs,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )?;

    // Pivot root to the new rootfs and unmount the oldroot.
    let oldroot = rootfs.join(".oldroot");
    std::fs::create_dir_all(&oldroot)?;
    pivot_root(rootfs, &oldroot)?;
    std::env::set_current_dir("/")?;
    umount2(".oldroot", MntFlags::MNT_DETACH)?;

    // Mount the proc vfs. We create /proc directly because we already pivot_root'd
    std::fs::create_dir_all("/proc")?;
    mount(
        Some("proc"),
        "/proc",
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )?;

    // Mount and treat the /dev vfs.
    setup_dev_vfs()?;

    // Mount and treat the /sys vfs.
    setup_sys_vfs()?;

    // Harden some files exposed by the kernel to the host and ofc to the container by making them
    // read-only or masking them completely with /dev/null.
    harden_vfs_files()?;

    // Remove old root after unmounting.
    let _ = std::fs::remove_dir("/.oldroot");

    sethostname("container")?;

    Ok(())
}

fn harden_vfs_files() -> anyhow::Result<()> {
    // Bind-mount certain files so they're mount points that can be re-mounted as read-only.
    let bind_files = [
        "/proc/bus",
        "/proc/fs",
        "/proc/irq",
        "/proc/sys",
        "/proc/sysrq-trigger",
    ];
    for file in bind_files {
        if !Path::new(file).exists() {
            continue;
        }
        mount(
            Some(file),
            file,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_PRIVATE,
            None::<&str>,
        )?;
        mount(
            None::<&str>,
            file,
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY,
            None::<&str>,
        )?;
    }

    // Mask certain files so they don't appear at all inside the container and the container can't
    // tinker with the host.
    let mask_files = [
        "/proc/asound",
        "/proc/interrupts",
        "/proc/kcore",
        "/proc/keys",
        "/proc/latency_stats",
        "/proc/timer_list",
        "/proc/timer_stats",
        "/proc/sched_debug",
        "/proc/acpi",
        "/proc/scsi",
        "/sys/firmware",
    ];
    for mfile in mask_files {
        let pth = Path::new(mfile);
        if pth.exists() && pth.is_dir() {
            mount(
                Some("tmpfs"),
                mfile,
                Some("tmpfs"),
                MsFlags::MS_RDONLY,
                None::<&str>,
            )?;
        } else if pth.exists() && pth.is_file() {
            mount(
                Some("/dev/null"),
                mfile,
                None::<&str>,
                MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_PRIVATE,
                None::<&str>,
            )?;
        } else {
            continue;
        }
    }
    Ok(())
}

fn setup_sys_vfs() -> anyhow::Result<()> {
    match std::fs::create_dir("/sys") {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => {
            anyhow::bail!("An error occurred when trying to check/create container /sys vfs: {e}")
        }
    }

    let default_flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
    let ro_flags = default_flags | MsFlags::MS_RDONLY;

    // Mount sysfs.
    mount(
        Some("sysfs"),
        "/sys",
        Some("sysfs"),
        default_flags,
        None::<&str>,
    )?;

    // Mount subordinate cgroup2 filesystem. This will be already isolated because when we forked,
    // we setup the container unsharing the CGROUP namespace.
    std::fs::create_dir_all("/sys/fs/cgroup")?;
    mount(
        Some("cgroup2"),
        "/sys/fs/cgroup",
        Some("cgroup2"),
        default_flags,
        None::<&str>,
    )?;

    // Make the /sys and /sys/fs/cgroup vfs read only by the container, by remounting them binded
    // with read only flags.

    mount(
        None::<&str>,
        "/sys",
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_BIND | ro_flags,
        None::<&str>,
    )?;

    mount(
        None::<&str>,
        "/sys/fs/cgroup",
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_BIND | ro_flags,
        None::<&str>,
    )?;

    Ok(())
}

fn setup_dev_vfs() -> anyhow::Result<()> {
    match std::fs::create_dir("/dev") {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => {
            anyhow::bail!("An error occurred when trying to check/create container /dev vfs: {e}")
        }
    }

    // First mount a tmpfs on /dev to be able to populate it with mknod calls to create the basic
    // devices.
    mount(
        Some("tmpfs"),
        "/dev",
        Some("tmpfs"),
        MsFlags::MS_STRICTATIME | MsFlags::MS_NOSUID,
        Some("mode=0755,size=65536k"),
    )?;

    // We're going to have to call chmod to each device to 666 explicitly, as mknod syscall alone
    // sets the mode before applying the umask (defaults to 022), making 666 -> 644, and leaving us
    // to chmod it.

    mknod(
        "/dev/null",
        SFlag::S_IFCHR,
        Mode::from_bits_truncate(0o666),
        makedev(1, 3),
    )?;
    std::fs::set_permissions("/dev/null", std::fs::Permissions::from_mode(0o666))?;

    mknod(
        "/dev/zero",
        SFlag::S_IFCHR,
        Mode::from_bits_truncate(0o666),
        makedev(1, 5),
    )?;
    std::fs::set_permissions("/dev/zero", std::fs::Permissions::from_mode(0o666))?;

    mknod(
        "/dev/full",
        SFlag::S_IFCHR,
        Mode::from_bits_truncate(0o666),
        makedev(1, 7),
    )?;
    std::fs::set_permissions("/dev/full", std::fs::Permissions::from_mode(0o666))?;

    mknod(
        "/dev/random",
        SFlag::S_IFCHR,
        Mode::from_bits_truncate(0o666),
        makedev(1, 8),
    )?;
    std::fs::set_permissions("/dev/random", std::fs::Permissions::from_mode(0o666))?;

    mknod(
        "/dev/urandom",
        SFlag::S_IFCHR,
        Mode::from_bits_truncate(0o666),
        makedev(1, 9),
    )?;
    std::fs::set_permissions("/dev/urandom", std::fs::Permissions::from_mode(0o666))?;

    mknod(
        "/dev/tty",
        SFlag::S_IFCHR,
        Mode::from_bits_truncate(0o666),
        makedev(5, 0),
    )?;
    std::fs::set_permissions("/dev/tty", std::fs::Permissions::from_mode(0o666))?;

    // After creating the necessary devices, we create the typical expected symlinks.
    std::os::unix::fs::symlink("/proc/self/fd", "/dev/fd")?;
    std::os::unix::fs::symlink("/proc/self/fd/0", "/dev/stdin")?;
    std::os::unix::fs::symlink("/proc/self/fd/1", "/dev/stdout")?;
    std::os::unix::fs::symlink("/proc/self/fd/2", "/dev/stderr")?;
    std::os::unix::fs::symlink("/proc/kcore", "/dev/core")?;

    // Finally, create the subordinate filesystems (/dev/pts, /dev/shm and /dev/mqueue)

    std::fs::create_dir_all("/dev/pts")?;
    mount(
        Some("devpts"),
        "/dev/pts",
        Some("devpts"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    )?;
    std::os::unix::fs::symlink("/dev/pts/ptmx", "/dev/ptmx")?;

    std::fs::create_dir_all("/dev/mqueue")?;
    mount(
        Some("mqueue"),
        "/dev/mqueue",
        Some("mqueue"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        None::<&str>,
    )?;

    std::fs::create_dir_all("/dev/shm")?;
    mount(
        Some("tmpfs"),
        "/dev/shm",
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some("mode=1777,size=67108864"),
    )?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct ContainerState {
    id: String,
    pidfile: String,
    rootfs: String,
    status: ContainerStatus,
    created_at: DateTime<Local>,
}

impl ContainerState {
    pub fn new(id: &str, pidfile: &str, rootfs: &str, status: ContainerStatus) -> Self {
        Self {
            id: id.to_string(),
            pidfile: pidfile.to_string(),
            rootfs: rootfs.to_string(),
            status,
            created_at: chrono::offset::Local::now(),
        }
    }

    pub fn get_by_id(id: &str) -> anyhow::Result<Self> {
        let ctr_path = format!("/run/nsc/{id}");
        let ctr_path = Path::new(&ctr_path);
        let state_path = ctr_path.join("state.json");

        if !state_path.exists() {
            anyhow::bail!("Could not get state file of container '{id}'");
        }
        let state_str = std::fs::read_to_string(state_path)?;
        let state: ContainerState = serde_json::from_str(&state_str)?;
        Ok(state)
    }

    pub fn update_status(&mut self, status: ContainerStatus) {
        self.status = status;
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let ctr_path = format!("/run/nsc/{}", self.id);
        let ctr_path = Path::new(&ctr_path);
        let state_path = ctr_path.join("state.json");
        let str_state = serde_json::to_string(&self)?;
        std::fs::write(&state_path, &str_state)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
enum ContainerStatus {
    Creating,
    Created,
    Running,
    Stopped,
    Killed,
    Exited,
}
