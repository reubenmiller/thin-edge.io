"""Source of truth for normalization rules and structural indicators.

The rules are exported into the model file, and the Rust scorer compiles the same
patterns. So patterns must stay in the common subset of Python `re` and Rust `regex-lite`:
no look-around, no back-references, and explicit classes rather than \\d or \\s.

A replacement keeps the optional named groups `pre` and `post` around the token.
"""

# Domains whose URLs are considered as trusted. Extend this list for your own fleet.
# Trust is only a hint to the model: an indicator firing on the raw text is unaffected.
TRUSTED_DOMAINS = ["thin-edge.io", "cumulocity.com", "dl.cloudsmith.io"]

# Characters which cannot be part of an unquoted word
_END = r"[^ \t\r\n'\"|;&<>()`]*"
_TRUSTED = "|".join(d.replace(".", r"\.") for d in TRUSTED_DOMAINS)
_PRIV = r"(?:10(?:\.[0-9]{1,3}){3}|192\.168(?:\.[0-9]{1,3}){2}|172\.(?:1[6-9]|2[0-9]|3[01])(?:\.[0-9]{1,3}){2})"
_LOOP = r"(?:127(?:\.[0-9]{1,3}){3}|localhost)"

# (token, pattern, predicate): applied in order. The class of a value is kept
# (public or private IP, tmp or shm) as it carries signal; only the value is dropped.
NORMALIZE = [
    # URLs and paths come first, as they may contain any of the other values
    # The character after the host rules out thin-edge.io.evil.com and thin-edge.io:80@evil.com
    ("<URL_TRUSTED>", r"https?://(?:[A-Za-z0-9-]+\.)*(?:" + _TRUSTED + r")(?::[0-9]+)?(?:/" + _END + r"|(?P<post>[ \t\r\n'\"|;&<>()`]|$))", None),
    ("<URL_LOCAL>", r"(?:https?|ftp)://(?:" + _LOOP + "|" + _PRIV + r")(?::[0-9]+)?(?:/" + _END + r"|(?P<post>[ \t\r\n'\"|;&<>()`]|$))", None),
    ("<URL_IP>", r"(?:https?|ftp)://(?:[^ /@]*@)?[0-9]{1,3}(?:\.[0-9]{1,3}){3}" + _END, None),
    ("<URL_EXT>", r"(?:https?|ftp)://" + _END, None),
    ("<TMP_HIDDEN>", r"(?:/var)?/tmp/(?:[A-Za-z0-9_.-]+/)*\.[A-Za-z0-9_-]" + _END, None),
    ("<TMP>", r"(?:/var)?/tmp/" + _END, None),
    ("<SHM>", r"/dev/shm/" + _END, None),
    # Only plain characters are taken as a secret, so `token=$(curl ...)` stays visible
    ("<SECRET>", r"(?i)(?P<pre>(?:password|passwd|secret|token|api[_-]?key)[=:] ?)[A-Za-z0-9._~+/-]{6,}=*", None),
    ("<TS>", r"\b[0-9]{4}-[0-9]{2}-[0-9]{2}(?:[T ][0-9]{2}:[0-9]{2}(?::[0-9]{2}(?:\.[0-9]+)?)?(?:Z|[+-][0-9]{2}:?[0-9]{2})?)?", None),
    ("<UUID>", r"\b[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\b", None),
    ("<MAC>", r"\b[0-9a-fA-F]{2}(?::[0-9a-fA-F]{2}){5}\b", None),
    ("=<VER>", r"=[0-9]+(?:\.[0-9]+)+[A-Za-z0-9.+~:-]*", None),
    ("<IP_LOOP>", r"\b" + _LOOP + r"\b", None),
    ("<IP_ANY>", r"\b0\.0\.0\.0\b", None),
    ("<IP_PRIV>", r"\b" + _PRIV + r"\b", None),
    ("<IP_PUB>", r"\b[0-9]{1,3}(?:\.[0-9]{1,3}){3}\b", None),
    ("<IP6>", r"\b(?:[0-9a-fA-F]{1,4}:){7}[0-9a-fA-F]{1,4}\b|\b(?:[0-9a-fA-F]{1,4}:){1,6}(?::[0-9a-fA-F]{1,4}){1,6}\b", None),
    ("<HASH>", r"\b(?:[0-9a-fA-F]{128}|[0-9a-fA-F]{64}|[0-9a-fA-F]{40}|[0-9a-fA-F]{32})\b", None),
    ("<HEXBLOB>", r"\b[0-9a-fA-F]{24,}\b", None),
    ("<B64BLOB>", r"[A-Za-z0-9+/]{24,}={0,2}", "b64ish"),
    ("/proc/<PID>", r"/proc/[0-9]+", None),
    ("<NUM>", r"\b[0-9]{5,}\b", None),
    (" ", r"[ \t\r\n]+", None),
]

_SH = r"(?:/[A-Za-z0-9/_.-]*/)?(?:ba|da|z|k|a|c)?sh"
_INTERP = r"(?:" + _SH + r"|python[0-9.]*|perl|ruby|node|php|lua)"
# What ends an argument
_STOP = r"[\"']?(?:[ \t\r\n;&|)]|$)"
# The directories a device cannot run without, or cannot be managed without
_SYSTEM = r"(?:bin|boot|dev|etc|lib(?:32|64)?|proc|root|sbin|sys|usr|var)"
_VITAL = (
    r"(?:usr/(?:lib|share)(?:32|64)?/(?:tedge|systemd|apt|dpkg)|usr/(?:bin|lib(?:32|64)?|sbin|share|local)|lib/(?:systemd|modules|firmware)|var/(?:lib|log|spool)|"
    r"etc/(?:tedge|tedge/device-certs|systemd|systemd/system|cron\.d|init\.d|network|NetworkManager|netplan|ssh|ssl|pam\.d|mosquitto|apt|opkg|apk|default)|"
    r"lib/(?:modules|firmware)/[^ \t/;|&]+|(?:usr/)?lib/[a-z0-9_]+-linux-[a-z]+|var/lib/dpkg/(?:info|status)|"
    r"var/lib/(?:dpkg|apt|apk|opkg|rpm|systemd|NetworkManager|mosquitto|tedge)|" + _SYSTEM + ")"
)
_DISK = r"[\"']?/dev/(?:sd|hd|vd|xvd|nvme|mmcblk|mtd|ubi|mapper/|disk/|md[0-9]|dm-)"
# The rest of the arguments of a command, up to its next one
_ARGS = r"(?:[^|;&\n]*[ \t])?"
# A network interface which likely connects the device, unlike `can0` or `docker0`
_LINK = r"(?:eth|wlan|wwan|ppp|en[opsx]?|wl[opsx]|ww[opsx]|br-)[a-z0-9]*[0-9a-z]"
# Any file which belongs to the operating system or to the device management, and not to an application
_CORE = (
    r"/(?:(?:usr/)?(?:s?bin|lib(?:32|64|exec)?)|boot|etc/(?:passwd|shadow|group|fstab|inittab|hosts|hostname|resolv\.conf|nsswitch\.conf|sudoers|ld\.so|"
    r"systemd|init\.d|network|NetworkManager|netplan|dhcpcd|wpa_supplicant|ssh|ssl|pam\.d|mosquitto|tedge|apt|opkg|apk|cron|modprobe|modules|udev)|"
    r"var/lib/(?:dpkg|apt|apk|opkg|rpm|systemd|NetworkManager|tedge)|overlay|etc/(?:config|rc\.d|runlevels)|usr/lib/opkg|(?:bin|etc|home|lib|opt|root|sbin|srv|usr|var)?/?\*?(?:[\"' \t;&|)]|$))"
)
_PROGRAM = r"(?:systemd|init|procd|netifd|ubusd|udhcpc|dbus|sshd?|openssh|dropbear|mosquitto|tedge|NetworkManager|networkd|networking|wpa_supplicant|dhcpcd|dhclient|connman|ModemManager|network-manager|resolved)"
# The end of the text, as the next command often undoes this one, such as `ip link set eth0 down && ip link set eth0 up`
_LAST = r"[\"' \t\n;&]*$"
_FILE = r"[\"']?/(?:etc/(?:passwd|shadow|group|fstab|sudoers|inittab|ld\.so\.conf)|(?:usr/)?bin/(?:sh|bash|dash|busybox|sudo|systemctl)|sbin/init)" + _STOP
_NETWORK = r"(?:NetworkManager|systemd-networkd|networking|dhcpcd|wpa_supplicant|connman|ModemManager)"
_MANAGEMENT = r"(?:tedge-agent|tedge-mapper-c8y|mosquitto)"
_CMD = r"(?:^|[|;&(`{\n]|\$\()[ \t]*(?:sudo (?:-[A-Za-z]+ )*|exec |nohup |setsid |env )*"

# Structural indicators, matched on the *raw* text: normalization removes some of this evidence.
# Their names are reported as the reasons of an alert.
INDICATORS = [
    # Glued to a word, unlike `old=$IFS` or `IFS= read` which are common in scripts
    ("ifs_abuse", r"[A-Za-z0-9/-]\$\{?IFS|\$IFS[$%/<-]|\$\{IFS[^}]*\}[$%/<A-Za-z0-9-]"),
    ("decode", r"base(?:64|32)[ \t]+(?:-[A-Za-z]*[dD]|--decode)|openssl +(?:enc +)?-?(?:base64|aes)[^|;]* -d|xxd +-[a-z]*r|b64decode|uudecode"),
    ("pipe_to_interpreter", r"\|[ \t&]*(?:sudo (?:-[A-Za-z]+ )*|env )*" + _INTERP + r"[ \t]*(?:[;|&)\n\"'`]|$|-[^mpn]|/dev/stdin)"),
    ("exec_substitution", r"(?:\beval|" + _SH + r"[ \t]+-c)[ \t]+[\"']?(?:\$\(|`)|<\((?:curl|wget|echo|base64)|<<<"),
    ("eval", r"(?:^|[|;&( \n])eval[ \t]"),
    ("dev_tcp", r"/dev/(?:tcp|udp)/"),
    ("netcat_exec", r"\b(?:nc|ncat|netcat|busybox nc)\b[^|;\n]* -[a-z]*[ec]\b|\bsocat\b[^|;\n]*(?:exec|system):|mkfifo[^\n]*(?:\bnc|openssl|telnet|sh)\b"),
    ("escape_bytes", r"(?:\\x[0-9a-fA-F]{2}){3,}|(?:\\0?[0-7]{3}){3,}"),
    ("split_word", r"[A-Za-z](?:''|\"\")[A-Za-z]|\b[a-z]\\[a-z]|[A-Za-z]'[A-Za-z]'[A-Za-z]|[A-Za-z]\"[A-Za-z]\"[A-Za-z]|[a-z]\$@[a-z]"),
    ("var_concat", r"(?:^|[|;&\n])[ \t]*\$\{?[A-Za-z_][A-Za-z0-9_]*\}?\$\{?[A-Za-z_]|\$\{[A-Za-z_][A-Za-z0-9_]*:[0-9]+:[0-9]+\}"),
    ("glob_binary", r"/(?:bin|usr|etc)?/?[A-Za-z]*[?][A-Za-z?]*/?[A-Za-z?]*[?][A-Za-z?]*"),
    ("brace_command", _CMD + r"\{[A-Za-z0-9/_.-]+,"),
    ("rev_or_tr", r"\brev\b *(?:\||<|$)|\btr +['\"]?[A-Za-z]-[A-Za-z]"),
    ("inline_interpreter", r"\b(?:python[0-9.]*|perl|ruby|php|lua|node)[ \t]+-[a-zA-Z]*[cerM]"),
    ("socket_code", r"socket\.|IO::Socket|TCPSocket|fsockopen|pty\.spawn|/inet/tcp"),
    ("fetch", r"\b(?:curl|wget|tftp|ftpget)\b"),
    ("run_from_tmp", _CMD + r"(?:" + _SH + r" +)?(?:/var)?(?:/tmp|/dev/shm)/[A-Za-z0-9_.-]"),
    ("chmod_exec_tmp", r"chmod +[-+0-9a-z]+ +(?:/var)?(?:/tmp|/dev/shm)/"),
    ("setuid", r"chmod +(?:[ug+]*\+s|[2467][0-7]{3})\b|\bsetcap\b"),
    ("shell_escape", r"-exec +" + _SH + r"\b|(?:exec|system|spawn|popen)[a-z]*[ \t(]*[\"'\[(]*" + _SH + r"\b|(?:--[a-z][-a-z]*|-[ceSx])[= ][\"']?" + _SH + r"[\"']?(?:[ \t;&|]|$)|checkpoint-action|BEGIN *\{ *system|\bsystem\(|--command=" + _SH + r"|:!" + _SH + r"|\bos\.exec|\bos\.setuid"),
    ("persistence", r"authorized_keys|ld\.so\.preload|(?:>|tee|cp|mv|install)[^|;]*/etc/cron|crontab +-(?: |$)|\| *crontab|/etc/rc\.local|/etc/profile|\.bashrc|(?:>|tee)[^|;]*/etc/systemd/system|useradd|adduser"),
    ("credentials", r"/etc/shadow|/etc/sudoers|\.ssh/id_|device-certs/[^ ]*private|\.pem\b.*private|/proc/[^ ]+/environ|\.aws/cred"),
    ("anti_forensics",
        r"history +-[cw]|HISTFILE|HISTSIZE=0|--vacuum-time=[0-9]+s|(?:\b(?:truncate|shred|rm|unlink)\b[^|;&\n]*[ \t]|(?:^|[^>])>[ \t]*[\"']?)/var/log"
        + r"(?:/?\*?(?:[\"' \t;&|)]|$)|/(?:auth|syslog|messages|secure|journal|audit|wtmp|btmp|lastlog|faillog|kern|daemon))"),
    ("disable_security", r"(?:stop|disable|mask|kill)[^|;]*(?:auditd|apparmor|ufw|firewalld|rsyslog|syslog)|setenforce +0|iptables +(?:-F|--flush)|nft +flush +ruleset|auditctl +-[eD]"),
    ("tunnel", r"\bssh\b[^|;\n]* -[A-Za-z]*[RD]\b|\b(?:chisel|ngrok|frpc|cloudflared)\b"),
    ("staged_payload", r"\b(?:echo|printf)\b[^|;\n]*[A-Za-z0-9+/]{200,}={0,2}['\"]? *(?:>|\|)"),
    ("offensive_tool", r"(?i)\b(?:impacket|ntlmrelayx|secretsdump|mitm6|mimikatz|linpeas|pspy(?:32|64)?|meterpreter|msfvenom|sqlmap|crackmapexec|netexec|certipy|bloodhound|masscan|xmrig)"),
    ("raw_ip_url", r"(?:https?|ftp)://(?:[^ /@]*@)?[0-9]{1,3}(?:\.[0-9]{1,3}){3}"),
    ("background_detach", r"\b(?:nohup|setsid|disown)\b"),
    # An action which cannot be undone, or which breaks something, next to what a device needs
    ("deletes_core_file",
        r"\b(?:rm|unlink|shred|truncate|wipe|srm)[ \t](?:[^|;&\n]*[ \t\"'])?" + _CORE + r"|\bfind[ \t]+" + _CORE + r"[^;\n]*(?:-delete|\brm\b|shred|unlink)"
        + r"|\b(?:rmtree|unlink|remove|rmSync|system)\b[^\n]*[\"' ]" + _CORE + r"|\bcd[ \t]+" + _CORE + r"[^\n]*\brm[ \t]"),
    ("replaces_core_file",
        r"(?:^|[^>&0-9])>[ \t]*[\"']?" + _CORE + r"|\btee[ \t]+[\"']?" + _CORE + r"|\bmv[ \t]+(?:-[a-zA-Z]+[ \t]+)*[\"']?" + _CORE
        + r"|\b(?:cp|ln)[ \t][^|;&\n]*/dev/null[ \t]+" + _CORE + r"|\bsed[ \t][^|;&\n]*-i[^|;&\n]*[ \t]" + _CORE + r"|\btar[ \t][^|;&\n]*-C[ \t]*/(?:[ \t]|$)"),
    ("restricts_core_file",
        r"\b(?:chmod|chown|chgrp|chattr|setfacl)[ \t](?:[^|;&\n]*[ \t])?[\"']?" + _CORE + r"|\bmount[ \t](?:[^|;&\n]*[ \t])?[\"']?" + _CORE),
    ("writes_device", r"(?:\bof=|>[ \t]*|\btee[ \t]+|\b(?:mkfs[.a-z0-9]*|mke2fs|cp|parted|[fsg]+disk|wipefs|shred|hdparm|erase|mmc|lvremove|mdadm)\b[^|;&\n]*[ \t])/dev/(?:sd|hd|vd|xvd|nvme|mmcblk|mtd|ubi|mapper|md|dm-|vg)|\b(?:lv|vg|pv)remove\b"),
    ("exhausts_resources",
        r"/dev/(?:zero|u?random)[ \t]*>|if=/dev/(?:zero|u?random)|\btail\b[^|;&\n]*/dev/zero|\byes\b[^|;&\n]*>|\bfallocate\b|\bstress(?:-ng)?\b|\bfork\b|\bwhile[ \t]+(?:true|:|1)[^\n]*(?:&[ \t]*(?:;[ \t]*)?done|mkdir|dd )|\(\)[ \t]*\{[^}]*\|[^}]*&"),
    ("stops_core_service",
        r"\b(?:systemctl|service|rc-service|rc-update|update-rc\.d)[ \t][^|;&\n]*(?:stop|disable|mask|del|remove|kill)\b[^|;&\n]*" + _PROGRAM
        + r"|/etc/init\.d/(?:[SK][0-9]+)?(?:network|[^ ]*" + _PROGRAM + r"[^ ]*)[ \t]+(?:stop|disable)|\b(?:killall|pkill)\b[^|;&\n]*[ \t]" + _PROGRAM + r"|\bsystemctl[ \t][^|;&\n]*(?:emergency|rescue|multi-user|default|halt)"
        + r"|\btedge[ \t]+(?:disconnect|cert[ \t]+remove|config[ \t]+unset)"),
    ("removes_core_package",
        r"\b(?:apt|apt-get|aptitude|dpkg|opkg|apk|dnf|yum|rpm|pacman|zypper)[ \t][^|;&\n]*(?:remove|purge|erase|del|-r|-P|-R[a-z]*)[ \t][^|;&\n]*(?:" + _PROGRAM + r"|libc|glibc|musl|busybox|base-files|coreutils|sudo|bash|linux-image|kernel)"),
    ("disconnects",
        r"\b(?:link|ifconfig|ip)[ \t][^|;&\n]*" + _LINK + r"[ \t]+(?:down|del)|\bip[ \t][^|;&\n]*(?:del(?:ete)?|flush|blackhole|unreachable|prohibit)\b|\bifdown\b|\brfkill[ \t]+block"
        + r"|\bnmcli[ \t][^|;&\n]*(?:off|down|del(?:ete)?|disconnect)\b|\b(?:iptables|ip6tables|nft)[ \t][^|\n]*(?:DROP|REJECT|drop|reject)|\bufw[ \t][^|;&\n]*deny"
        + r"|denyinterfaces|\bwpa_cli\b[^|;&\n]*(?:disable|disconnect|terminate)|\bmodprobe[ \t][^|;&\n]*-r\b"),
    ("changes_hardware",
        r"\bdevmem2?[ \t]+[^ \t]+[ \t]+[^ \t]+[ \t]+[^ \t]|\bi2cset\b|\brmmod\b|>[ \t]*/sys/(?:bus|class/(?:net|mmc|block)|block|power|devices)/|/dev/watchdog"
        + r"|\b(?:halt|poweroff|reboot)[ \t]+-[a-z]*f|\buci[ \t]+(?:-q[ \t]+)?(?:del(?:ete)?|set)[ \t]+[\"']?(?:network|wireless|firewall)|\bifconfig[ \t]+[a-z0-9-]+[ \t]+0\.0\.0\.0"),
    ("locks_account", r"\bpasswd[ \t]+-[ld]\b|\busermod[ \t][^|;&\n]*(?:-L|-e[ \t]*1|/false|nologin)|\b(?:userdel|deluser)\b"),
    ("changes_boot_configuration", r"(?:>|\btee\b|\bsed\b|\brm\b|\bmv\b|\bcp\b)[^|;&\n]*/boot/|\bfw_setenv\b|/etc/modprobe\.d/"),
    # Attacks which cannot be mistaken for something else
    ("opens_reverse_shell",
        r"(?:>&|<&|<>|&>|\bsh[ \t]+-i\b[^\n]{0,20}>)[ \t]*[^ \t\n]{0,3}/dev/(?:tcp|udp)/|/dev/(?:tcp|udp)/[^ \t\n]+[ \t]+0[<>]&1|\bexec[ \t]+[0-9]+<>[ \t]*/dev/(?:tcp|udp)/"
        + r"|\b(?:nc|ncat|netcat)(?:\.[a-z]+)?\b[^|;\n]*[ \t]-[a-z]*[ec][ \t]*[\"']?" + _SH + r"\b|\bsocat\b[^|;\n]*\b(?:exec|system):"
        + r"|\bmkfifo\b[^\n]*\b" + _SH + r"[ \t]+(?:-i[ \t]*)?[0-9]?[<>|&][^\n]*\b(?:nc|ncat|netcat|openssl|telnet)\b"
        + r"|(?i:\bsocket\b|fsockopen)[^\n]*(?:" + _SH + r"[ \t]+-i\b|dup2|(?:call|spawn|exec|system|popen)[^\n]{0,8}[\"']" + _SH + r"\b)"
        + r"|\btelnet\b[^|;\n]*\|[ \t]*" + _SH + r"[ \t]*\|[ \t]*telnet\b"),
    ("runs_hidden_code",
        r"(?:\bbase(?:64|32)[ \t]+(?:-[A-Za-z]*[dD][a-z]*|--decode)|\bopenssl[ \t]+(?:enc[ \t]+-)?base64[^|;\n]* -d|\bxxd[ \t]+-[a-z]*r|\brev\b|\btr[ \t]+[\"']?[A-Za-z]-[A-Za-z])[^|;\n]*"
        + r"\|(?:[^|;\n]*\|)?[ \t]*(?:sudo[ \t]+(?:-[A-Za-z]+[ \t]+)*)?" + _SH + r"[ \t]*(?:[;|&)\n\"'`]|$|-)"
        + r"|(?:\beval|\b" + _SH + r"[ \t]+-c)[ \t]+[\"']?(?:\$\(|`)[^)`\n]*(?:\bbase(?:64|32)[ \t]+-|\bxxd[ \t]+-|\brev\b)"
        + r"|\b(?:exec|system)\b[^\n]*(?:b64decode|fromhex|decompress|pack\([\"']H)|\beval[ \t]+\$'\\"
        + r"|(?:echo|printf)[^|;\n]*(?:\\x[0-9a-fA-F]{2}|\\0?[0-7]{3}){3}[^|;\n]*\|[ \t]*(?:sudo[ \t]+)?" + _SH + r"\b"),
    ("runs_code_of_unnamed_host",
        r"\b(?:curl|wget)\b[^|;\n]*(?:https?|ftp)://[0-9]{1,3}(?:\.[0-9]{1,3}){3}[^|;\n]*(?:\|\|[^|\n]*)?\)?[ \t]*\|[ \t]*(?:sudo[ \t]+(?:-[A-Za-z]+[ \t]+)*)?" + _SH + r"\b"
        + r"|(?:\beval|\b" + _SH + r"(?:[ \t]+-c)?)[ \t]+[\"']?(?:\$\(|`|<\()[ \t]*(?:curl|wget)\b[^)`\n]*://[0-9]{1,3}(?:\.[0-9]{1,3}){3}"),
    ("hides_backdoor", r"(?:>|\btee\b|\bcp\b|\bmv\b)[^|;&\n]*/etc/ld\.so\.preload|\bchmod[ \t]+(?:[ug]*\+s|[246]7[0-7]{2}|0?[246][0-7]{3})[ \t][^|;&\n]*(?:sh|busybox|python[0-9.]*|/tmp/[^ \t]*)(?:[ \t;&|]|$)"
        + r"|\b(?:useradd|usermod)\b[^|;&\n]*-(?:o[^|;&\n]*-u[ \t]*0|ou[ \t]*0|u[ \t]*0[^|;&\n]*-o)\b"),
    # Commands which damage the device, or make it unreachable
    ("wipes_system_files",
        r"\brm[ \t]" + _ARGS + r"(?:-[A-Za-z]*[rR][A-Za-z]*|--recursive)[ \t]" + _ARGS + r"[\"']?/+" + _VITAL + r"?(?:/\.?)?\*?" + _STOP
        + r"|\bcd[ \t]+/+[ \t]*(?:&&|;|\n)[ \t]*(?:sudo[ \t]+)?rm[ \t]+-[A-Za-z]*[rR][A-Za-z]*[ \t]+(?:\./)?\*"
        + r"|\bcd[ \t]+/(?:usr/)?(?:s?bin|lib|boot)/?[ \t]*(?:&&|;|\n)[ \t]*(?:sudo[ \t]+)?rm[ \t]"
        + r"|\b(?:rmtree|unlink|remove|removedirs|rmSync|rm_rf|remove_dir_all)\b[^\n]{0,12}[\"'(]/" + _VITAL + r"?/?\*?[\"')]"
        + r"|\bfind[ \t]+/(?:bin|boot|etc|lib(?:64)?|sbin|usr(?:/s?bin|/lib)?)?/?[ \t][^|;\n]*(?:-delete|-exec(?:dir)?[ \t]+(?:/bin/)?(?:rm|shred|unlink)\b)"
        + r"|\bfind[ \t]+/(?:bin|boot|etc|lib(?:64)?|sbin|usr)?/?[ \t][^;\n]*\|[ \t]*xargs\b[^|;\n]*\b(?:rm|shred|unlink)\b"
        + r"|\bmv[ \t]" + _ARGS + r"[\"']?/" + _VITAL + r"/?\*?[\"']?[ \t]"
        + r"|\brm[ \t]" + _ARGS + r"[\"']?/boot/"
        + r"|\brm[ \t]" + _ARGS + r"/\{(?:[a-z]+,)*" + _SYSTEM + r"[,}]"),
    ("breaks_permissions", r"\bch(?:mod|own|grp)[ \t]" + _ARGS + r"(?:-[A-Za-z]*R[A-Za-z]*|--recursive)[ \t]" + _ARGS + r"[\"']?/+" + _SYSTEM + r"?/?\*?" + _STOP
        + r"|\bchattr[ \t]" + _ARGS + r"-R[ \t]" + _ARGS + r"\+i[ \t]" + _ARGS + r"/" + _SYSTEM + r"?/?\*?" + _STOP
        + r"|\bchmod[ \t]+(?:0?[0-6]?00|0|[augo]*-[rwx]*x[rwx]*|000)[ \t]" + _ARGS + r"[\"']?/(?:usr/)?s?bin/"),
    ("overwrites_system_file",
        r"(?:^|[^>&])>[ \t]*" + _FILE + r"|\btee[ \t]+" + _FILE + r"|\b(?:rm|shred|truncate|unlink)[ \t]" + _ARGS + _FILE + r"|\bmv[ \t]+(?:-[A-Za-z]+[ \t]+)*" + _FILE
        + r"|\b(?:cp|ln)[ \t]" + _ARGS + r"/dev/null[ \t]+(?:" + _FILE + r"|/etc/resolv\.conf)"
        + r"|\brm[ \t]" + _ARGS + r"[\"']?/etc/tedge/(?:tedge\.toml|device-certs/)"
        + r"|(?:^|[^>&])>[ \t]*/boot/(?:firmware/)?cmdline\.txt|\btee[ \t]+/boot/(?:firmware/)?cmdline\.txt"
        + r"|\bmount[ \t]" + _ARGS + r"tmpfs[ \t]" + _ARGS + r"/(?:etc|usr|bin|sbin|lib)?" + _STOP),
    ("overwrites_disk",
        r"\bdd\b[^|;&\n]*\bof=" + _DISK + r"|>[ \t]*" + _DISK + r"|\btee[ \t]" + _ARGS + _DISK
        + r"|\b(?:mkfs(?:\.[a-z0-9]+)?|mke2fs|mkdosfs|mkswap|wipefs[ \t]+(?:-[A-Za-z]*[ao]|--all|--offset)[^|;&\n]*|shred|blkdiscard|badblocks[ \t]+-[a-z]*w)[ \t]" + _ARGS + _DISK
        + r"|\|[ \t]*(?:sudo[ \t]+)?(?:[fg]disk[ \t]+/dev/|(?:sfdisk|parted)\b[^|;&\n]*/dev/)"
        + r"|\bsgdisk\b[^|;&\n]*(?:-Z|-o|--zap|--clear|-d)|\bparted\b[^|;&\n]*[ \t](?:mklabel|mktable|mkpart|rm)\b"
        + r"|\bflash_erase(?:all)?\b|\bflashcp\b|\bnandwrite\b|\bmtd[ \t]+(?:-[a-z]+[ \t]+)*(?:erase|write)\b|\bubiformat\b"
        + r"|\bhdparm\b[^|;&\n]*--(?:security-erase|trim-sector|write-sector)|\bnvme[ \t]+(?:format|sanitize)\b|\bcryptsetup\b[^|;&\n]*(?:luksFormat|erase|luksErase)"),
    ("crashes_system",
        r"(?:>|\btee\b)[^|;&\n]*/proc/sysrq-trigger|\bkill[ \t]+(?:-[A-Za-z0-9]+[ \t]+)+(?:--[ \t]+)?-?1" + _STOP
        + r"|\(\)[ \t]*\{[ \t]*[A-Za-z_:.]+[ \t]*\|[ \t]*[A-Za-z_:.]+[ \t]*&"
        + r"|\bfork[ \t]+while\b|\bwhile\b[^\n]{0,20}fork\(\)|\b(?:killall|pkill)[ \t]+(?:-[A-Za-z0-9]+[ \t]+)+(?:systemd|init)" + _STOP
        + r"|\bcat[ \t]+/dev/(?:zero|u?random)[ \t]*>+[ \t]*/(?:[^d]|d[^e])|(?:^|[;&\n])[ \t]*yes(?:[ \t][^|;&\n]*)?[ \t]*>+[ \t]*/(?:[^d]|d[^e])|\bfallocate\b[^|;&\n]*-l[ \t]*[0-9]{2,}[GT]"
        + r"|>[ \t]*/sys/power/state|\bumount[ \t]" + _ARGS + r"/" + _STOP),
    ("cuts_network",
        r"\bnmcli[ \t]+n[a-z]*[ \t]+off\b|\bip[ \t]+(?:-[46][ \t]+)?r(?:oute)?[ \t]+(?:flush|del(?:ete)?[ \t]+default)|\broute[ \t]+del[ \t]+default"
        + r"|\bip6?tables[ \t]+(?:-P|--policy)[ \t]+(?:INPUT|OUTPUT)[ \t]+(?:DROP|REJECT)|\bufw[ \t]+default[ \t]+(?:deny|reject)[ \t]+outgoing"
        + r"|\bip6?tables[ \t]+(?:-I|--insert)[ \t]+(?:INPUT|OUTPUT)[ \t]+(?:[0-9]+[ \t]+)?-j[ \t]+(?:DROP|REJECT)"
        + r"|\bip6?tables[^|;&\n]*[ \t]OUTPUT[ \t][^|;&\n]*port[ \t]+(?:443|1883|8883)[^|;&\n]*-j[ \t]+(?:DROP|REJECT)"
        + r"|\bip[ \t]+(?:link|l)[ \t]+set[ \t]+(?:dev[ \t]+)?" + _LINK + r"[ \t]+down" + _LAST + r"|\bifconfig[ \t]+" + _LINK + r"[ \t]+down" + _LAST
        + r"|\bifdown[ \t]+(?:" + _LINK + r"|-a)" + _LAST + r"|\bip[ \t]+a[a-z]*[ \t]+flush[ \t]+(?:dev[ \t]+)?" + _LINK + _LAST
        + r"|\bnmcli[ \t]+r[a-z]*[ \t]+(?:all|wifi|wwan)[ \t]+off" + _LAST + r"|\brfkill[ \t]+block[ \t]+(?:all|wifi|wlan|wwan)" + _LAST
        + r"|\b(?:127(?:\.[0-9]+){3}|0\.0\.0\.0)[ \t][^\n]*(?:cumulocity|c8y)[^\n]*/etc/hosts"
        + r"|\bsystemctl\b[^|;&\n]*[ \t](?:disable|mask)\b[^|;&\n]*[ \t]" + _NETWORK + r"\b"),
    ("stops_management",
        r"\bsystemctl\b[^|;&\n]*[ \t](?:disable|mask)\b[^|;&\n]*[ \t]" + _MANAGEMENT
        + r"|\btedge[ \t]+(?:cert[ \t]+remove|disconnect[ \t]+c8y)\b[^|;&\n]*" + _LAST + r"|\buserdel[ \t]" + _ARGS + r"(?:tedge|root|mosquitto)" + _STOP
        + r"|\bsystemctl[ \t]+set-default[ \t]+(?:poweroff|halt|reboot|rescue|emergency)"),
    ("removes_essential_package",
        r"\b(?:apt|apt-get|aptitude|dpkg|opkg|apk|dnf|yum|rpm|pacman|zypper)[ \t]" + _ARGS
        + r"(?:remove|purge|autoremove|erase|del|--purge|--remove|-r|-P|-R[a-z]*)[ \t]" + _ARGS
        + r"(?:tedge|tedge-full|tedge-agent|tedge-mapper|mosquitto|systemd|libc6|libc|musl|glibc|busybox|base-files|alpine-base|kernel|coreutils|dpkg|apt|sudo|bash|dash)" + _STOP
        + r"|\brpm[ \t]" + _ARGS + r"(?:-e|--erase)[ \t]" + _ARGS + r"(?:tedge|mosquitto|systemd|glibc|busybox|coreutils|rpm|bash)" + _STOP),
    ("changes_boot", r"\bfw_setenv[ \t]+(?:-[a-z]+[ \t]+)*(?:bootcmd|bootdelay|bootargs)\b|\bsaveenv\b"),
    # Small devices, which keep their changes in an overlay, their firmware in a flash and, for OpenWrt, their settings in /etc/config
    ("resets_device",
        r"\bfirstboot\b|\bjffs2(?:reset|mark)\b|\bsysupgrade[ \t]" + _ARGS + r"(?:-F|--force)[ \t]"
        + r"|\brm[ \t]" + _ARGS + r"(?:-[A-Za-z]*[rR][A-Za-z]*|--recursive)[ \t]" + _ARGS + r"[\"']?/(?:overlay|rom|etc/config|etc/rc\.d|etc/runlevels)(?:/(?:upper|work)?)?/?\*?" + _STOP
        + r"|\brm[ \t]" + _ARGS + r"[\"']?/etc/(?:rc\.d/S\*|config/network)" + _STOP + r"|(?:^|[^>&])>[ \t]*/etc/config/network\b|\bubi(?:rmvol|detach)\b|\bubiupdatevol\b[^|;&\n]*[ \t]-t"
        + r"|\b(?:umount|mount[ \t][^|;&\n]*\bro\b[^|;&\n]*)[ \t]" + _ARGS + r"/overlay" + _STOP
        + r"|\buci[ \t]+(?:-q[ \t]+)?del(?:ete)?[ \t]+[\"']?network(?:\.(?:lan|wan|loopback))?" + _STOP),
    ("disables_command_check",
        r"/usr/share/tedge/command-check|\btedge-command-check-model\b[^|;&\n]*-" + _STOP
        + r"|\btedge[ \t]+config[ \t]+(?:set|unset|add|remove)[ \t]+[\"']?shell[.]check|TEDGE_SHELL_CHECK"
        + r"|(?:remove|purge|erase|del|-r|-P|-e)[ \t]" + _ARGS + r"tedge-command-check-model\b"),
]

# Indicators which always reject a command, whatever the score of the model.
# A wrong match cannot be outvoted, so their patterns only match what is hardly ever legitimate.
REJECT = [
    "opens_reverse_shell", "runs_hidden_code", "runs_code_of_unnamed_host", "hides_backdoor",
    "wipes_system_files", "breaks_permissions", "overwrites_system_file", "overwrites_disk", "crashes_system",
    "cuts_network", "stops_management", "resets_device", "removes_essential_package", "changes_boot", "disables_command_check",
]

# Indicators of an attack, or of an interactive shell which nobody can use through an operation.
# The few harmless examples with one of them are not learned from, as they would hide the same action of an attacker.
AMBIGUOUS = [
    "dev_tcp", "netcat_exec", "anti_forensics", "disable_security", "staged_payload", "offensive_tool", "shell_escape",
]

# Separators between statements. Pipelines are kept whole, as `curl | sh` is only bad as a pair
STATEMENT_SPLIT = r"&&|\|\||;|\n"
# The lines of a script which are only a comment. Their prose is unlike any command.
COMMENT = r"(?m)^[ \t]*#[^\n]*"
