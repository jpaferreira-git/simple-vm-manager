#!/usr/bin/env bash
# Generalizes a Linux VM before it's made a template, so the VMs made from it don't clash: each
# one gets its own machine ID (and with it its own DHCP client ID), its own SSH host keys, and no
# leftovers tied to the template's network cards. First it installs, or updates, XenServer's guest
# agent to the newest XenServer offers, so they all have it. Then it shuts the VM down.
#
# Simple VM Manager's Make Template shows the command that runs it, to paste in the VM's terminal
# (or its console):
#
#   u=https://raw.githubusercontent.com/jpaferreira-git/simple-vm-manager/main/generalize/linux.sh; (curl -fsSL $u || wget -qO- $u) | sudo bash
#
# Options, after "sudo bash -s --":  --dry-run  only says what it would do
#                                    --no-poweroff  leaves the VM on at the end
#                                    --no-agent  leaves XenServer's agent as it is
#                                    --agent-only  only installs or updates XenServer's agent:
#                                                  no generalizing, and the VM stays on
# For Debian, Ubuntu, Rocky/Alma/RHEL, Fedora, openSUSE and Arch (with systemd). Run it as root.
#
# Free software under the MIT license, given as it is, with no warranty: read it before you run it.
# Improvements are welcome, as a pull request (see README.md here). Copies of the app out there
# link to this path: keep it.

# Everything is in functions and runs from the last line, so a download cut short runs nothing.

DRY=
POWEROFF=1
AGENT=1
ONLY_AGENT=
FAILED=
AGENT_FAILED=
UNIT=svm-ssh-host-keys.service
DOCS="https://github.com/jpaferreira-git/simple-vm-manager/tree/main/generalize"

# ASCII only: the Linux console's fonts (what a VM's console shows) lack most symbols
done_() { printf '  + %s\n' "$*"; }
none()  { printf '  . %s\n' "$*"; }
fail()  { printf '  x %s\n' "$*"; FAILED=1; }
warn()  { printf '  ! %s\n' "$*"; }
would() { printf '      would run: %s\n' "$*"; }

# Runs a command; with --dry-run only shows it
run() {
    if [[ -n $DRY ]]; then
        would "$*"
        return 0
    fi
    "$@"
}

# 0. XenServer's guest agent (xe-guest-utilities): what tells XenServer a VM's IP addresses, its
#    memory in use and its system. (Its drivers, for disks and network, are in the kernel, which
#    the system's own updates keep up to date.) XenServer offers it as a download only, not in a
#    package repository, so it's checked here, and the newest installed when this one is older or
#    missing: every VM made from the template then has it.

# XenServer's downloads page, which links to the newest Linux agent (there's no fixed "latest"
# address), and what it linked to when this was written: used when the page can't be read
AGENT_PAGE=https://www.xenserver.com/downloads
AGENT_KNOWN=https://downloads.xenserver.com/vm-tools-linux/10.0.0-1-149/LinuxGuestTools-10.0.0-1.tar.gz
AGENT_KNOWN_SHA256=6c98745d5f411d4da549eca2efe401a30ea5f793c10bce9535f8d9162f5087e5

# Downloads $1 to $2 (or prints it): curl, or wget where there's no curl (Debian)
fetch() {
    if command -v curl >/dev/null; then
        if [[ -n ${2:-} ]]; then curl -fsSL -o "$2" "$1"; else curl -fsSL "$1"; fi
    elif command -v wget >/dev/null; then
        wget -q -O "${2:--}" "$1"
    else
        return 127
    fi
}

# Whether this is a VM on XenServer (or Xen): any of the signs, as a VM's kernel may show only
# some of them (/proc/xen only once xenfs is loaded, /sys/hypervisor only where it's built in)
is_xen() {
    [[ -d /proc/xen || -d /sys/bus/xen/devices || $(cat /sys/hypervisor/type 2>/dev/null) == xen ]] && return 0
    [[ $(systemd-detect-virt --vm 2>/dev/null) == xen ]] && return 0
    grep -qsi '^xen' /sys/class/dmi/id/sys_vendor
}

# The newest Linux agent XenServer's downloads page links to; the known one if it can't be read
agent_url() {
    local url
    url=$(fetch "$AGENT_PAGE" 2>/dev/null \
        | grep -o 'https://downloads\.xenserver\.com/vm-tools-linux/[^"'"'"' <>]*/LinuxGuestTools-[0-9][0-9A-Za-z.-]*\.tar\.gz' \
        | sort -V | tail -n 1)
    printf '%s\n' "${url:-$AGENT_KNOWN}"
}

# The agent's version installed here, if any
agent_installed() {
    if command -v dpkg-query >/dev/null; then
        dpkg-query -W -f='${Status} ${Version}\n' xe-guest-utilities 2>/dev/null | awk '$3 == "installed" { print $4 }'
    elif command -v rpm >/dev/null && rpm -q --quiet xe-guest-utilities; then
        rpm -q --qf '%{VERSION}-%{RELEASE}\n' xe-guest-utilities | sort -V | tail -n 1
    fi
}

# Whether version $1 is older than $2
older() {
    if command -v dpkg >/dev/null; then
        dpkg --compare-versions "$1" lt "$2"
    else
        [[ $1 != "$2" && $(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n 1) == "$1" ]]
    fi
}

# Its service: XenServer's .deb starts it with an init script only, which newer systemd doesn't
# run any more, so on Debian and Ubuntu it gets this unit (as the .rpm has)
agent_unit() {
    cat <<EOF
# From Simple VM Manager's generalize script ($DOCS),
# as XenServer's own .rpm has it: XenServer's .deb starts it with an init script only.
[Unit]
Description=Linux Guest Agent
ConditionVirtualization=xen
Wants=network-online.target
After=network-online.target

[Service]
# (xenfs on /proc/xen where it isn't there yet, as its init script does)
ExecStartPre=-/bin/sh -c 'if [ -d /proc/xen ] && [ ! -e /proc/xen/capabilities ]; then mount -t xenfs xenfs /proc/xen; fi'
ExecStartPre=/usr/sbin/xe-linux-distribution /var/cache/xe-linux-distribution
ExecStart=/usr/sbin/xe-daemon

[Install]
WantedBy=multi-user.target
EOF
}

# The files in package $1 ($2: deb or rpm) that another package here has too, each as its path
# and that package's name. Debian's and Ubuntu's xenstore-utils (openSUSE's xen-tools-domU...)
# have the same xenstore commands XenServer's package brings, and neither dpkg nor rpm installs
# over another package's files: those are left out, and the system's own kept (the agent itself
# doesn't use them).
taken() {
    local f out owner
    if [[ $2 == deb ]]; then
        dpkg-deb --fsys-tarfile "$1" | tar -t
    else
        rpm -qlp "$1"
    fi 2>/dev/null | while read -r f; do
        f=${f#.}
        [[ -z $f || $f == */ ]] && continue
        [[ -d $f && ! -L $f ]] && continue
        if [[ $2 == deb ]]; then
            owner=$(dpkg-query -S "$f" 2>/dev/null | grep -v '^diversion' | sed 's/: \/.*//; s/, /\n/g' \
                | sed 's/:.*//' | grep -vx xe-guest-utilities | head -n 1)
        elif out=$(rpm -qf --qf '%{NAME}\n' "$f" 2>/dev/null); then
            owner=$(grep -v '^xe-guest-utilities' <<<"$out" | head -n 1)
        else
            owner=
        fi
        [[ -n $owner ]] && printf '%s\t%s\n' "$f" "$owner"
    done
}

# Says which files were kept from the system's own packages: $1 the first one's path, $2 how many,
# $3 the package
kept_note() {
    local more=
    (( $2 == 2 )) && more=" and 1 more file"
    (( $2 > 2 )) && more=" and $(($2 - 1)) more files"
    echo "      (kept this system's own $1$more, from $3)"
}

# Makes .deb $1 again as $2, in folder $3, without the files after it (dpkg's --path-exclude
# would still refuse them)
deb_without() {
    local in=$1 out=$2 root=$3 f
    shift 3
    dpkg-deb -R "$in" "$root" || return 1
    for f in "$@"; do
        rm -f "$root$f"
        if [[ -f $root/DEBIAN/md5sums ]]; then
            awk -v f="${f#/}" '$2 != f' "$root/DEBIAN/md5sums" >"$root/md5sums" && mv "$root/md5sums" "$root/DEBIAN/md5sums"
        fi
    done
    dpkg-deb -b "$root" "$out" >/dev/null
}

# Installs the agent from its unpacked download $1, for this system's packages ($2: deb or rpm)
# and processor ($3: x86_64 or i386), as XenServer's install.sh does (without its guess at the
# distribution, which misses some: Mint, openSUSE, Debian testing...)
agent_install() {
    local dir=$1 family=$2 arch=$3 pkg p f owner
    local -a skip=() owners=()
    if [[ $family == deb ]]; then
        pkg=("$dir"/xe-guest-utilities_*_"${arch/x86_64/amd64}".deb)
        [[ -f ${pkg[0]} ]] || return 1
    else
        pkg=("$dir"/xe-guest-utilities-[0-9]*."$arch".rpm "$dir"/xe-guest-utilities-xenstore-[0-9]*."$arch".rpm)
        [[ -f ${pkg[0]} && -f ${pkg[1]} ]] || return 1
    fi
    for p in "${pkg[@]}"; do
        while IFS=$'\t' read -r f owner; do
            skip+=("$f")
            owners+=("$owner")
        done < <(taken "$p" "$family")
    done
    if [[ $family == deb ]]; then
        if (( ${#skip[@]} )); then
            deb_without "${pkg[0]}" "$dir/agent.deb" "$dir/agent" "${skip[@]}" >"$dir/dpkg.log" 2>&1 \
                || { tail -n 5 "$dir/dpkg.log" | sed 's/^/      /'; return 1; }
            pkg=("$dir/agent.deb")
        fi
        agent_unit >/etc/systemd/system/xe-linux-distribution.service || return 1
        systemctl daemon-reload 2>/dev/null
        # (what dpkg says only if it fails)
        if ! DEBIAN_FRONTEND=noninteractive dpkg -i "${pkg[0]}" >"$dir/dpkg.log" 2>&1; then
            tail -n 5 "$dir/dpkg.log" | sed 's/^/      /'
            return 1
        fi
        # Ubuntu's own older package ran it as xe-daemon.service (with proc-xen.mount), gone with
        # it: stopped, or it runs on beside the new one until the VM restarts, and their links,
        # left dangling, removed
        [[ -d /run/systemd/system ]] && systemctl stop xe-daemon.service 2>/dev/null
        find /etc/systemd/system -xtype l \( -name xe-daemon.service -o -name proc-xen.mount \) -delete 2>/dev/null
        systemctl daemon-reload 2>/dev/null
    else
        rpm -U --quiet "${skip[@]/#/--excludepath=}" "${pkg[@]}" 2>&1 | sed 's/^/      /'
        [[ ${PIPESTATUS[0]} == 0 ]] || return 1
    fi
    (( ${#skip[@]} )) && kept_note "${skip[0]}" "${#skip[@]}" "${owners[0]}"
    # as XenServer's install.sh does: the VM says where it is on the network as soon as it's
    # moved to another server
    if [[ $(cat /proc/sys/net/ipv4/conf/all/arp_notify 2>/dev/null) == 0 && ! -e /etc/sysctl.d/10-enable-arp-notify.conf ]]; then
        echo "net.ipv4.conf.all.arp_notify = 1" >/etc/sysctl.d/10-enable-arp-notify.conf
    fi
}

# The agent's service on, and on at every start
agent_running() {
    [[ -d /run/systemd/system ]] || return 0
    systemctl enable --now xe-linux-distribution.service >/dev/null 2>&1 \
        || warn "XenServer's agent didn't start: see systemctl status xe-linux-distribution"
}

# A step of the agent's that failed: the VM stays on, so it's seen
agent_fail() {
    fail "$*"
    AGENT_FAILED=1
}

agent() {
    [[ -n $AGENT ]] || return 0
    if ! is_xen; then
        none "Not a XenServer VM: its agent left out"
        return
    fi
    local arch family
    case $(uname -m) in
        x86_64) arch=x86_64 ;;
        i?86) arch=i386 ;;
        *) warn "XenServer's agent is for Intel/AMD processors only: left out"; return ;;
    esac
    if command -v dpkg >/dev/null && command -v apt-get >/dev/null; then
        family=deb
    elif command -v rpm >/dev/null && { command -v dnf || command -v yum || command -v zypper; } >/dev/null; then
        family=rpm
    else
        warn "XenServer has no agent package for this system: left as it is"
        return
    fi
    local url latest have tmp dir
    url=$(agent_url)
    latest=${url##*/LinuxGuestTools-}
    latest=${latest%.tar.gz}
    have=$(agent_installed)
    if [[ -n $have ]] && ! older "$have" "$latest"; then
        done_ "XenServer's agent is up to date ($have)"
        [[ -n $DRY ]] || agent_running
        return
    fi
    if [[ -n $DRY ]]; then
        would "install XenServer's agent $latest (now: ${have:-none}) from $url"
        return
    fi
    tmp=$(mktemp -d) || { agent_fail "Couldn't make a folder for XenServer's agent: left as it is"; return; }
    if ! fetch "$url" "$tmp/agent.tar.gz"; then
        agent_fail "Couldn't download XenServer's agent ($url): left as it is"
    elif [[ $url == "$AGENT_KNOWN" ]] && command -v sha256sum >/dev/null \
        && ! echo "$AGENT_KNOWN_SHA256  $tmp/agent.tar.gz" | sha256sum -c --status; then
        agent_fail "XenServer's agent download isn't the one expected: left as it is"
    elif ! tar -xzf "$tmp/agent.tar.gz" -C "$tmp" --no-same-owner; then
        agent_fail "Couldn't unpack XenServer's agent: left as it is"
    else
        dir=("$tmp"/LinuxGuestTools-*/)
        if agent_install "${dir[0]%/}" "$family" "$arch"; then
            agent_running
            if [[ -n $have ]]; then
                done_ "XenServer's agent updated from $have to $latest"
            else
                done_ "XenServer's agent installed: $latest"
            fi
            echo "      (downloaded from XenServer, under its download terms: $AGENT_PAGE)"
        else
            agent_fail "Couldn't install XenServer's agent $latest: left as it was"
        fi
    fi
    rm -rf "$tmp"
}

# 1. Machine ID. Left empty, systemd makes a new one when the VM first starts. DHCP client IDs,
#    journald and much else come from it, so two VMs with the same one get in each other's way.
machine_id() {
    if [[ -f /etc/machine-id ]]; then
        if run truncate -s 0 /etc/machine-id; then
            done_ "Machine ID cleared: each VM makes its own when it first starts"
        else
            fail "Couldn't clear /etc/machine-id"
        fi
    else
        none "No machine ID to clear"
    fi
    # D-Bus's own copy, where it isn't just a link to /etc/machine-id
    if [[ -f /var/lib/dbus/machine-id && ! -L /var/lib/dbus/machine-id ]]; then
        if run rm -f /var/lib/dbus/machine-id; then
            done_ "D-Bus's copy of the machine ID removed"
        else
            fail "Couldn't remove /var/lib/dbus/machine-id"
        fi
    fi
}

# Whether SSH makes the host keys it's missing when it starts: Rocky/RHEL/Fedora (sshd-keygen),
# openSUSE (sshd-gen-keys-start) and Arch (sshdgenkeys) do; Debian and Ubuntu don't.
ssh_makes_own_keys() {
    local d f
    for d in /etc/systemd/system /usr/lib/systemd/system /lib/systemd/system; do
        for f in sshd-keygen@.service sshd-keygen.service sshdgenkeys.service; do
            [[ -e $d/$f ]] && return 0
        done
        for f in ssh.service sshd.service; do
            grep -qs -e keygen -e gen-keys "$d/$f" && return 0
        done
    done
    return 1
}

# The service that makes the SSH host keys at startup, for systems whose SSH doesn't ($1: ssh-keygen)
unit_text() {
    cat <<EOF
# From Simple VM Manager's generalize script ($DOCS):
# this system's SSH doesn't make its host keys when they're missing, so this does, at startup.
[Unit]
Description=Make this machine's own SSH host keys
Documentation=$DOCS
ConditionPathExistsGlob=!/etc/ssh/ssh_host_*_key
Before=ssh.service sshd.service

[Service]
Type=oneshot
ExecStart=$1 -A

[Install]
WantedBy=multi-user.target
EOF
}

# 2. SSH host keys: the VM's identity to SSH clients. Removed here; each VM makes its own.
ssh_keys() {
    local keys=(/etc/ssh/ssh_host_*)
    if [[ ! -e ${keys[0]} ]]; then
        none "No SSH host keys"
        return
    fi
    if run rm -f "${keys[@]}"; then
        done_ "SSH host keys removed: each VM makes its own"
    else
        fail "Couldn't remove the SSH host keys (/etc/ssh/ssh_host_*)"
        return
    fi
    ssh_makes_own_keys && return
    # Debian and Ubuntu: without keys SSH wouldn't start, so a small service makes them when the
    # VM starts, before SSH (and does nothing once they're there)
    local keygen
    keygen=$(command -v ssh-keygen) || keygen=/usr/bin/ssh-keygen
    if [[ ! -d /etc/systemd/system ]]; then
        fail "No systemd here: on each VM made from it, run: sudo ssh-keygen -A"
        return
    fi
    if [[ -n $DRY ]]; then
        would "write /etc/systemd/system/$UNIT (runs $keygen -A at startup, before SSH)"
        would "ln -sf ../$UNIT /etc/systemd/system/multi-user.target.wants/$UNIT"
        return
    fi
    if unit_text "$keygen" >"/etc/systemd/system/$UNIT" \
        && mkdir -p /etc/systemd/system/multi-user.target.wants \
        && ln -sf "../$UNIT" "/etc/systemd/system/multi-user.target.wants/$UNIT"; then
        done_ "Each VM makes its SSH host keys when it starts ($UNIT)"
    else
        fail "Couldn't add $UNIT: on each VM made from it, run: sudo ssh-keygen -A"
    fi
}

# 3. Network: the addresses the template got from DHCP, and settings tied to its cards' MAC
#    addresses (the VMs made from it get cards with new ones)
network() {
    local f changed=
    shopt -s nullglob
    # (client leases only: /var/lib/dhcp/dhcpd.leases is a DHCP server's, if this VM is one)
    local leases=(/var/lib/dhcp/dhclient* /var/lib/dhclient/*.lease*
                  /var/lib/NetworkManager/*.lease /var/lib/NetworkManager/dhclient-*
                  /var/lib/wicked/lease-*)
    if ((${#leases[@]})); then
        if run rm -f "${leases[@]}"; then
            done_ "DHCP leases removed (${#leases[@]})"
        else
            fail "Couldn't remove the DHCP leases"
        fi
    fi
    # old systems' names for cards, by MAC address
    if [[ -f /etc/udev/rules.d/70-persistent-net.rules ]]; then
        run rm -f /etc/udev/rules.d/70-persistent-net.rules && changed=1
    fi
    # RHEL/CentOS ifcfg files (and openSUSE's) with HWADDR=
    for f in /etc/sysconfig/network-scripts/ifcfg-* /etc/sysconfig/network/ifcfg-*; do
        grep -qs '^HWADDR=' "$f" && run sed -i '/^HWADDR=/d' "$f" && changed=1
    done
    # NetworkManager connections tied to a MAC address
    for f in /etc/NetworkManager/system-connections/*; do
        grep -qs '^mac-address=' "$f" && run sed -i '/^mac-address=/d' "$f" && changed=1
    done
    shopt -u nullglob
    if [[ -n $changed ]]; then
        done_ "Network settings no longer tied to the template's MAC addresses"
    fi
    # netplan's "match: macaddress" (cloud images) is YAML, left as it is: said instead. Where
    # cloud-init wrote it, cloud-init writes it again for a VM it sets up as a new one.
    if grep -qs -i 'macaddress' /etc/netplan/*.yaml; then
        warn "/etc/netplan matches a MAC address: unless cloud-init sets up each VM, take that match out"
    fi
}

# 4. The random seed systemd keeps between starts: the same in every copy otherwise
random_seed() {
    if [[ -f /var/lib/systemd/random-seed ]]; then
        if run rm -f /var/lib/systemd/random-seed; then
            done_ "Random seed removed"
        else
            fail "Couldn't remove /var/lib/systemd/random-seed"
        fi
    fi
}

main() {
    local a
    for a in "$@"; do
        case $a in
            --dry-run) DRY=1 ;;
            --no-poweroff) POWEROFF= ;;
            --no-agent) AGENT= ;;
            --agent-only) ONLY_AGENT=1 ;;
            *) printf 'Unknown option: %s (there are --dry-run, --no-poweroff, --no-agent and --agent-only)\n' "$a"; return 2 ;;
        esac
    done
    if [[ -z $DRY && $EUID -ne 0 ]]; then
        echo "Run it as root: with sudo, or as root without it."
        return 1
    fi

    if [[ -n $ONLY_AGENT ]]; then
        echo "XenServer's agent for this VM (Simple VM Manager)"
        [[ -n $DRY ]] && echo "Dry run: nothing is changed."
        AGENT=1
        agent
        if [[ -n $FAILED ]]; then
            echo
            echo "XenServer's agent is left as it was (see above)."
            return 1
        fi
        return 0
    fi

    echo "Generalizing this VM for a template (Simple VM Manager)"
    if [[ -n $DRY ]]; then
        echo "Dry run: nothing is changed."
    else
        echo "Starting in 5 seconds: Ctrl+C stops it."
        sleep 5
    fi

    agent
    machine_id
    ssh_keys
    network
    random_seed

    if [[ -n $FAILED ]]; then
        echo
        echo "Not everything went through (marked x above): it stays on. See to those, then run it again."
        if [[ -n $AGENT_FAILED ]]; then
            echo "To leave XenServer's agent as it is, run the same command with \"-s -- --no-agent\" after \"sudo bash\"."
        fi
        return 1
    fi
    echo
    echo "Done. Each VM made from it is named $(uname -n) at first: give it its own name with"
    echo "  sudo hostnamectl set-hostname NEW-NAME"
    if [[ -n $DRY ]]; then
        echo "(It would shut down now.)"
    elif [[ -n $POWEROFF ]]; then
        echo "Shutting down now. Then make the template in Simple VM Manager."
        sync
        poweroff
    else
        echo "Shut it down, then make the template in Simple VM Manager (don't start it again first)."
    fi
}

main "$@"
