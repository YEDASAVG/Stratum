//! Finding our own container id, so the collector never reads its own output.

/// Files Docker (and Podman) bind-mount from the container's own directory.
const CONTAINER_FILES: [&str; 3] = ["/etc/hostname", "/etc/hosts", "/etc/resolv.conf"];

/// The container id in a `/proc/self/mountinfo` text, if this process runs in
/// a Docker or Podman container.
///
/// Docker bind-mounts `<data-root>/containers/<64 hex>/hostname` (and `hosts`,
/// `resolv.conf`) onto `/etc/hostname` and friends. This works on cgroup v1 and
/// v2 alike, unlike `/proc/self/cgroup`, which shows only `0::/` on v2.
///
/// Only mounts whose mount point is one of those three files count. A process
/// on the Docker host itself also sees `.../containers/<id>/mounts/shm` lines
/// for other running containers; those must not be taken for our own id.
pub fn container_id_from_mountinfo(text: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for line in text.lines() {
        // Fields: id parent major:minor root mount_point options ... - fstype ...
        let mut fields = line.split(' ');
        let (Some(root), Some(mount_point)) = (fields.nth(3), fields.next()) else {
            continue;
        };
        if !CONTAINER_FILES.contains(&mount_point) {
            continue;
        }
        if let Some(id) = id_in_path(root) {
            if mount_point == "/etc/hostname" {
                return Some(id);
            }
            found.get_or_insert(id);
        }
    }
    found
}

/// A `containers/<64 hex>/` component anywhere in `path`. Matches Docker's
/// `/var/lib/docker/containers/<id>/`, a moved data-root (`/containers/<id>/`
/// when it is its own filesystem, `/@docker/containers/<id>/` on btrfs) and
/// Podman's `overlay-containers/<id>/userdata/`.
fn id_in_path(path: &str) -> Option<String> {
    const MARK: &str = "containers/";
    for (at, _) in path.match_indices(MARK) {
        let rest = &path.as_bytes()[at + MARK.len()..];
        if rest.len() > 64 && rest[64] == b'/' && rest[..64].iter().all(u8::is_ascii_hexdigit) {
            let id = std::str::from_utf8(&rest[..64]).ok()?;
            return Some(id.to_ascii_lowercase());
        }
    }
    None
}

/// Our own container id: from `/proc/self/mountinfo`, else `HOSTNAME` when it
/// looks like a short container id (12 or more hex characters, Docker's
/// default hostname). The result may be a prefix of the full id. None when
/// not running in a container (or when the hostname was changed).
pub fn detect_self_container_id() -> Option<String> {
    if let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo")
        && let Some(id) = container_id_from_mountinfo(&text)
    {
        return Some(id);
    }
    let host = std::env::var("HOSTNAME").ok()?;
    let host = host.trim();
    if host.len() >= 12 && host.len() <= 64 && host.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(host.to_ascii_lowercase());
    }
    None
}

/// True when `id` (a full container id) is `self_id` or starts with it.
pub(crate) fn same_container(id: &str, self_id: &str) -> bool {
    let self_id = self_id.trim();
    !self_id.is_empty() && !id.is_empty() && (id.starts_with(self_id) || self_id.starts_with(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4c1e7d5ef0a3b2c19d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c";
    const OTHER: &str = "9f8e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c5b4a39281706f5e4d3c2b1a0";

    /// Docker 24 on Ubuntu 22.04, cgroup v2 (unified), overlay2 root.
    fn cgroup_v2_sample() -> String {
        format!(
            "1279 1060 0:208 / / rw,relatime master:445 - overlay overlay rw,lowerdir=/var/lib/docker/overlay2/l/QX3V:/var/lib/docker/overlay2/l/7HTU,upperdir=/var/lib/docker/overlay2/9f1c2b/diff,workdir=/var/lib/docker/overlay2/9f1c2b/work\n\
             1280 1279 0:211 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw\n\
             1281 1279 0:212 / /dev rw,nosuid - tmpfs tmpfs rw,size=65536k,mode=755,inode64\n\
             1282 1281 0:213 / /dev/pts rw,nosuid,noexec,relatime - devpts devpts rw,gid=5,mode=620,ptmxmode=666\n\
             1283 1279 0:214 / /sys ro,nosuid,nodev,noexec,relatime - sysfs sysfs ro\n\
             1284 1283 0:30 / /sys/fs/cgroup ro,nosuid,nodev,noexec,relatime - cgroup2 cgroup rw,nsdelegate,memory_recursiveprot\n\
             1285 1281 0:210 / /dev/mqueue rw,nosuid,nodev,noexec,relatime - mqueue mqueue rw\n\
             1286 1281 0:215 / /dev/shm rw,nosuid,nodev,noexec,relatime - tmpfs shm rw,size=65536k,inode64\n\
             1287 1279 259:2 /var/lib/docker/containers/{ID}/resolv.conf /etc/resolv.conf rw,relatime - ext4 /dev/nvme0n1p2 rw,errors=remount-ro\n\
             1288 1279 259:2 /var/lib/docker/containers/{ID}/hostname /etc/hostname rw,relatime - ext4 /dev/nvme0n1p2 rw,errors=remount-ro\n\
             1289 1279 259:2 /var/lib/docker/containers/{ID}/hosts /etc/hosts rw,relatime - ext4 /dev/nvme0n1p2 rw,errors=remount-ro\n\
             1061 1280 0:211 /bus /proc/bus ro,nosuid,nodev,noexec,relatime - proc proc rw\n\
             1062 1280 0:211 /sys /proc/sys ro,nosuid,nodev,noexec,relatime - proc proc rw\n"
        )
    }

    /// Docker 19.03 on CentOS 7, cgroup v1 (one mount per controller, each
    /// rooted at /docker/<id>), xfs root, no /etc/hostname mount listed first.
    fn cgroup_v1_sample() -> String {
        format!(
            "243 167 0:47 / / rw,relatime - overlay overlay rw,lowerdir=/var/lib/docker/overlay2/l/ABCD:/var/lib/docker/overlay2/l/EFGH,upperdir=/var/lib/docker/overlay2/3e5f/diff,workdir=/var/lib/docker/overlay2/3e5f/work\n\
             244 243 0:52 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw\n\
             245 243 0:53 / /dev rw,nosuid - tmpfs tmpfs rw,size=65536k,mode=755\n\
             248 243 0:56 / /sys ro,nosuid,nodev,noexec,relatime - sysfs sysfs ro\n\
             249 248 0:57 / /sys/fs/cgroup ro,nosuid,nodev,noexec,relatime - tmpfs tmpfs rw,mode=755\n\
             250 249 0:20 /docker/{ID} /sys/fs/cgroup/systemd ro,nosuid,nodev,noexec,relatime master:7 - cgroup cgroup rw,xattr,release_agent=/usr/lib/systemd/systemd-cgroups-agent,name=systemd\n\
             251 249 0:23 /docker/{ID} /sys/fs/cgroup/cpu,cpuacct ro,nosuid,nodev,noexec,relatime master:8 - cgroup cgroup rw,cpu,cpuacct\n\
             252 249 0:24 /docker/{ID} /sys/fs/cgroup/memory ro,nosuid,nodev,noexec,relatime master:9 - cgroup cgroup rw,memory\n\
             253 249 0:25 /docker/{ID} /sys/fs/cgroup/pids ro,nosuid,nodev,noexec,relatime master:10 - cgroup cgroup rw,pids\n\
             260 243 253:0 /var/lib/docker/containers/{ID}/resolv.conf /etc/resolv.conf rw,relatime - xfs /dev/mapper/centos-root rw,attr2,inode64,noquota\n\
             261 243 253:0 /var/lib/docker/containers/{ID}/hostname /etc/hostname rw,relatime - xfs /dev/mapper/centos-root rw,attr2,inode64,noquota\n\
             262 243 253:0 /var/lib/docker/containers/{ID}/hosts /etc/hosts rw,relatime - xfs /dev/mapper/centos-root rw,attr2,inode64,noquota\n\
             263 245 0:51 / /dev/mqueue rw,nosuid,nodev,noexec,relatime - mqueue mqueue rw\n"
        )
    }

    /// A process on the Docker host: it sees the shm mounts of running
    /// containers, which must not be mistaken for our own id.
    fn host_sample() -> String {
        format!(
            "22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,errors=remount-ro\n\
             25 22 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw\n\
             29 22 0:26 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:9 - cgroup2 cgroup2 rw,nsdelegate,memory_recursiveprot\n\
             600 22 0:50 / /var/lib/docker/overlay2/9f1c2b/merged rw,relatime shared:290 - overlay overlay rw,lowerdir=/var/lib/docker/overlay2/l/QX3V,upperdir=/var/lib/docker/overlay2/9f1c2b/diff,workdir=/var/lib/docker/overlay2/9f1c2b/work\n\
             612 22 0:52 / /var/lib/docker/containers/{OTHER}/mounts/shm rw,nosuid,nodev,noexec,relatime shared:300 - tmpfs shm rw,size=65536k,inode64\n"
        )
    }

    #[test]
    fn c5_mountinfo_cgroup_v2_sample() {
        assert_eq!(
            container_id_from_mountinfo(&cgroup_v2_sample()).as_deref(),
            Some(ID)
        );
    }

    #[test]
    fn c5_mountinfo_cgroup_v1_sample() {
        assert_eq!(
            container_id_from_mountinfo(&cgroup_v1_sample()).as_deref(),
            Some(ID)
        );
    }

    #[test]
    fn c5_mountinfo_on_the_host_finds_nothing() {
        assert_eq!(container_id_from_mountinfo(&host_sample()), None);
        assert_eq!(container_id_from_mountinfo(""), None);
    }

    #[test]
    fn c5_mountinfo_moved_data_root_and_podman() {
        // /var/lib/docker on its own filesystem: the root is relative to it.
        let own_fs = format!(
            "900 800 8:17 /containers/{ID}/hosts /etc/hosts rw,relatime - ext4 /dev/sdb1 rw\n"
        );
        assert_eq!(container_id_from_mountinfo(&own_fs).as_deref(), Some(ID));
        // btrfs subvolume (Unraid, openSUSE).
        let btrfs = format!(
            "900 800 0:40 /@docker/containers/{ID}/resolv.conf /etc/resolv.conf rw,relatime - btrfs /dev/sda2 rw,subvol=/@docker\n"
        );
        assert_eq!(container_id_from_mountinfo(&btrfs).as_deref(), Some(ID));
        let podman = format!(
            "700 600 0:44 /var/lib/containers/storage/overlay-containers/{ID}/userdata/hostname /etc/hostname rw,nosuid,nodev,relatime - tmpfs tmpfs rw\n"
        );
        assert_eq!(container_id_from_mountinfo(&podman).as_deref(), Some(ID));
    }

    #[test]
    fn c5_mountinfo_prefers_hostname_mount() {
        let text = format!(
            "1 0 8:1 /var/lib/docker/containers/{OTHER}/resolv.conf /etc/resolv.conf rw - ext4 /dev/sda1 rw\n\
             2 0 8:1 /var/lib/docker/containers/{ID}/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n"
        );
        assert_eq!(container_id_from_mountinfo(&text).as_deref(), Some(ID));
    }

    #[test]
    fn c5_mountinfo_rejects_short_or_non_hex_ids() {
        let text = "1 0 8:1 /var/lib/docker/containers/abc123/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n\
                    2 0 8:1 /var/lib/docker/containers/zzzz7d5ef0a3b2c19d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n";
        assert_eq!(container_id_from_mountinfo(text), None);
    }

    #[test]
    fn c5_same_container_matches_prefixes() {
        assert!(same_container(ID, ID));
        assert!(same_container(ID, &ID[..12]));
        assert!(!same_container(OTHER, &ID[..12]));
        assert!(!same_container(ID, ""));
    }
}
