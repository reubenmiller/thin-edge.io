"""Source of truth for normalization rules and structural indicators.

The rules are exported into the model file, and the Rust scorer compiles the same
patterns. So patterns must stay in the common subset of Python `re` and Rust `regex`:
no look-around, no back-references, and explicit ASCII classes rather than \\d or \\s.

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
    ("<TMP>", r"(?i)(?:%te?mp%|\$env:te?mp|[a-z]:\\windows\\temp|(?:[a-z]:\\users\\[^\\ '\"]+|%userprofile%|\$env:userprofile)\\appdata\\local\\temp)(?:\\" + _END + ")?", None),
    ("C:\\Users\\<USER>", r"(?i)\b[a-z]:\\users\\[^\\ \t\r\n'\"|;&<>()]+", None),
    ("/Users/<USER>", r"/Users/[A-Za-z0-9_.-]+", None),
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
_CMD = r"(?:^|[|;&(`{\n]|\$\()[ \t]*(?:sudo (?:-[A-Za-z]+ )*|exec |nohup |setsid |env )*"

# Structural indicators, matched on the *raw* text: normalization removes some of this evidence.
# Their names are reported as the reasons of an alert.
INDICATORS = [
    # Glued to a word, unlike `old=$IFS` or `IFS= read` which are common in scripts
    ("ifs_abuse", r"[A-Za-z0-9/-]\$\{?IFS|\$IFS[$%/<-]|\$\{IFS[^}]*\}[$%/<A-Za-z0-9-]"),
    ("decode", r"base(?:64|32)[ \t]+(?:-[A-Za-z]*[dD]|--decode)|openssl +(?:enc +)?-?(?:base64|aes)[^|;]* -d|xxd +-[a-z]*r|b64decode|uudecode"),
    ("pipe_to_interpreter", r"\|[ \t&]*(?:sudo (?:-[A-Za-z]+ )*|env )*" + _INTERP + r"(?:[ \t;|&)\n]|$)"),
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
    ("shell_escape", r"-exec +" + _SH + r"\b|checkpoint-action|BEGIN *\{ *system|\bsystem\(|--command=" + _SH + r"|:!" + _SH + r"|\bos\.exec|\bos\.setuid"),
    ("persistence", r"authorized_keys|ld\.so\.preload|(?:>|tee|cp|mv|install)[^|;]*/etc/cron|crontab +-(?: |$)|\| *crontab|/etc/rc\.local|/etc/profile|\.bashrc|(?:>|tee)[^|;]*/etc/systemd/system|useradd|adduser"),
    ("credentials", r"/etc/shadow|/etc/sudoers|\.ssh/id_|device-certs/[^ ]*private|\.pem\b.*private|/proc/[^ ]+/environ|\.aws/cred"),
    ("anti_forensics", r"history +-[cw]|HISTFILE|HISTSIZE=0|/var/log/[^ ]*[^|;]*(?:truncate|shred)|(?:truncate|shred)[^|;]*/var/log|(?:^|[^>])> *[\"']?/var/log|--vacuum-time=[0-9]+s|rm +-[a-z]+ +/var/log"),
    ("disable_security", r"(?:stop|disable|mask|kill)[^|;]*(?:auditd|command-guard|suspicious-command|apparmor|ufw|firewalld|rsyslog|syslog)|setenforce +0|iptables +(?:-F|--flush)|auditctl +-[eD]|(?:>|tee|cp|mv|rm|sed|touch|ln)[^|;]*(?:/etc/tedge/operations/|command-guard|suspicious-command)"),
    ("destructive", r"rm +-[a-zA-Z]*[rf][a-zA-Z]* +(?:--no-preserve-root +)?(?:/|/\*|/(?:etc|usr|var|boot|bin|lib)/?\*?)(?:[ ;&|]|$)|dd +[^|;]*of=/dev/|mkfs|:\(\) *\{"),
    ("tunnel", r"\bssh\b[^|;\n]* -[A-Za-z]*[RD]\b|\b(?:chisel|ngrok|frpc|cloudflared)\b"),
    ("staged_payload", r"\b(?:echo|printf)\b[^|;\n]*[A-Za-z0-9+/]{200,}={0,2}['\"]? *(?:>|\|)"),
    ("offensive_tool", r"(?i)\b(?:impacket|ntlmrelayx|secretsdump|mitm6|mimikatz|linpeas|pspy(?:32|64)?|meterpreter|msfvenom|sqlmap|crackmapexec|netexec|certipy|bloodhound|masscan|xmrig)"),
    ("raw_ip_url", r"(?:https?|ftp)://(?:[^ /@]*@)?[0-9]{1,3}(?:\.[0-9]{1,3}){3}"),
    # Windows, whose commands and options are not case-sensitive
    ("encoded_powershell", r"(?i)\b(?:powershell|pwsh)(?:\.exe)?\b[^|;\n]* [-/]e(?:c|n[a-z]*)?[ \t]+[\"']?[a-z0-9+/=]{16,}|frombase64string"),
    ("powershell_evasion", r"(?i)[ \t][-/]w[a-z]*[ \t]+(?:hidden|1)\b|[-/]ex?e?c?[a-z]*[ \t]+(?:bypass|unrestricted)\b|\bset-executionpolicy\b"),
    ("powershell_download", r"(?i)\bdownload(?:string|file|data)\b|\bnet\.webclient\b|\binvoke-webrequest\b|\biwr\b|\binvoke-restmethod\b|\birm\b|\bstart-bitstransfer\b"),
    ("invoke_expression", r"(?i)\binvoke-expression\b|(?:^|[|;&({ \t])iex(?:[ \t(]|$)|\[scriptblock\]::create"),
    ("windows_download", r"(?i)\bcertutil(?:\.exe)?\b[^|\n]*[-/](?:urlcache|verifyctl|decode)|\bbitsadmin\b[^|\n]*/(?:transfer|addfile)|\bdesktopimgdownldr\b"),
    ("windows_proxy_exec", r"(?i)\b(?:mshta|regsvr32|rundll32|msiexec|wmic|cmstp|installutil|odbcconf)(?:\.exe)?\b[^|\n]*(?:https?:|javascript:|vbscript:|scrobj|comsvcs|process[ \t]+call[ \t]+create)"),
    ("caret_obfuscation", r"[A-Za-z]\^[A-Za-z]+\^?[A-Za-z]*\^[A-Za-z]|(?:'[^'+\n]{1,8}'[ \t]*\+[ \t]*){3,}|\[char\][ \t]*(?:0x)?[0-9a-fA-F]+"),
    ("windows_persistence", r"(?i)\bschtasks(?:\.exe)?\b[^|\n]*/create|\b(?:reg(?:\.exe)?[ \t]+add|set-itemproperty|new-itemproperty)\b[^|\n]*\\(?:run(?:once)?|winlogon|image file execution options)\b|\bregister-scheduledtask\b|\\start menu\\programs\\startup"),
    ("windows_account", r"(?i)\bnet1?(?:\.exe)?[ \t]+(?:user|localgroup)\b[^|\n]*[ \t]/add\b|\bnew-localuser\b|\badd-localgroupmember\b"),
    ("windows_credentials", r"(?i)\breg(?:\.exe)?[ \t]+save[ \t]+[\"']?hk(?:lm|ey_local_machine)\\(?:sam|system|security)|\blsass\b|\bminidump\b|\bntds\.dit\b|\bvaultcmd\b|\bcmdkey\b[^|\n]*/list"),
    ("windows_recovery", r"(?i)\bvssadmin\b[^|\n]*\b(?:delete|resize)\b|\bwmic\b[^|\n]*shadowcopy[^|\n]*delete|\bwbadmin\b[^|\n]*\bdelete\b|\bbcdedit\b[^|\n]*(?:recoveryenabled|ignoreallfailures|safeboot)"),
    ("windows_security_off", r"(?i)\b(?:set|add)-mppreference\b[^|\n]*-(?:disable|exclusion)|\bnetsh\b[^|\n]*firewall[^|\n]*\b(?:off|disable)\b|\bwevtutil\b[^|\n]*[ \t](?:cl|clear-log)\b|\bclear-eventlog\b|\bamsi(?:utils|initfailed|scanbuffer)|\b(?:sc|net)(?:\.exe)?[ \t]+(?:stop|delete|config)[ \t]+\"?(?:windefend|sense|mpssvc|eventlog)|\bfltmc\b[^|\n]*unload"),
    # macOS
    ("macos_persistence", r"/Library/Launch(?:Agents|Daemons)/|\blaunchctl[ \t]+(?:load|bootstrap|submit)\b|\bloginhook\b"),
    ("macos_credentials", r"\bsecurity[ \t]+(?:dump-keychain|find-(?:generic|internet)-password|unlock-keychain|export)\b|login\.keychain|\bosascript\b[^\n]*(?:password|hidden answer)"),
    ("macos_security_off", r"\bspctl\b[^|;\n]*--(?:global|master)-disable|\bcsrutil[ \t]+disable|\bxattr\b[^|;\n]*com\.apple\.quarantine|\bTCC\.db\b|\btccutil[ \t]+reset"),
    ("macos_account", r"\bdscl\b[^|;\n]*[ \t]-?(?:create|append)\b|\bsysadminctl\b[^|;\n]*-addUser"),
    ("osascript", r"\bosascript[ \t]+-|\bdo shell script\b"),
    ("background_detach", r"\b(?:nohup|setsid|disown)\b"),
]

# Indicators which are always reported, whatever the score of the model: these actions are
# sensitive enough on a device to be worth an alert even when legitimate. They also cover
# techniques missing from the training data, whose indicators would get no weight.
POLICY = [
    "ifs_abuse", "dev_tcp", "netcat_exec", "setuid", "persistence", "credentials",
    "anti_forensics", "disable_security", "destructive", "tunnel",
    "staged_payload", "offensive_tool",
    "windows_account", "windows_credentials", "windows_recovery", "windows_security_off",
    "macos_credentials", "macos_security_off", "macos_account",
]

# Separators between statements. Pipelines are kept whole, as `curl | sh` is only bad as a pair
STATEMENT_SPLIT = r"&&|\|\||;|\n"
# The lines of a script which are only a comment. Their prose is unlike any command.
COMMENT = r"(?m)^[ \t]*#[^\n]*"
