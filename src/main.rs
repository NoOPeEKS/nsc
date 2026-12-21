use nix::mount::umount2;
use nix::mount::{MntFlags, MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use nix::sys::wait::waitpid;
use nix::unistd::{ForkResult, fork};
use nix::unistd::{pivot_root, sethostname};
use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::{path::Path, process};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        return Err(anyhow::anyhow!(
            "usage: nsc <cmd> <rootfs> <initcmd> [args...]"
        ));
    }

    match args[1].as_str() {
        "run" => {
            let rootfs = Path::new(&args[2]);
            let cmd_name = &args[3];
            // TODO: Check what happens if no cmd args.
            let cmd_args = &args[4..];
            println!("Parent running {} as PID {}", cmd_name, process::id());
            // Just like we would with `unshare --pid --fork --uts --mount`
            unshare(CloneFlags::CLONE_NEWPID | CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWUTS)?;

            match unsafe { fork() }? {
                ForkResult::Parent { child } => {
                    waitpid(child, None)?;
                }
                ForkResult::Child => {
                    setup_container(rootfs)?;
                    // Replaces this process with the target command (which stays PID 1)
                    // Only returns if exec fails.
                    let err = Command::new(cmd_name).args(cmd_args).exec();
                    return Err(err.into());
                }
            }
        }
        "start" => {
            todo!("Start command not implemented.")
        }
        "kill" => {
            todo!("Kill command not implemented.")
        }
        _ => {}
    }

    Ok(())
}

fn setup_container(rootfs: &Path) -> anyhow::Result<()> {
    // First create the cGroup for the container
    let cgroup = Path::new("/sys/fs/cgroup/demo-container");
    match std::fs::create_dir(cgroup) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => anyhow::bail!("An error occured when trying to create container cgroup."),
    }
    std::fs::write(cgroup.join("pids.max"), "20")?;
    std::fs::write(cgroup.join("cgroup.procs"), process::id().to_string())?;

    sethostname("container")?;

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
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )?;

    // Pivot root to the new rootfs and unmount the oldroot.
    let oldroot = rootfs.join(".oldroot");
    std::fs::create_dir_all(&oldroot)?;
    pivot_root(rootfs, &oldroot)?;
    std::env::set_current_dir("/")?;
    umount2(".oldroot", MntFlags::MNT_DETACH)?;

    // Mount the proc vfs.
    mount(
        Some("proc"),
        "/proc",
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )?;

    // Remove old root after unmounting.
    let _ = std::fs::remove_dir("/.oldroot");

    Ok(())
}
