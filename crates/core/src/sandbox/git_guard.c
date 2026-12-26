/*
 * superviser-git-guard: kernel-enforced SECCOMP_RET_USER_NOTIF filesystem guard
 * for Linux VMs sharing macOS case-insensitive APFS folders via VirtioFS.
 *
 * Prevents sandboxed processes inside the Linux VM from creating, modifying,
 * renaming, unlinking, linking, or changing metadata on any `.git` entry
 * (including ASCII case variants like `.GIT`/`.Git`, APFS Unicode default-ignorable
 * spellings like `.\u200dgit`/`.git\ufeff`, newly created `.git` directories when
 * none existed at VM start, and arbitrarily nested repos/submodules) under the
 * protected VirtioFS mount roots (`/workspace`, `/folders`), while allowing normal
 * read-only `git status` / `git diff` / `git log` and unrestricted `.git` usage in
 * container-local paths (`/tmp`, `/home/agent`).
 *
 * Zero-TOCTOU design:
 *  - Read-only `openat` / `open` calls are allowed directly in-kernel by BPF.
 *  - `io_uring_setup` and `open_by_handle_at` are denied in-kernel with EPERM.
 *  - Every mutating path syscall traps to the supervisor, which copies the path
 *    from tracee memory, validates every path component and symlink target from
 *    root/dirfd, and executes the syscall itself on the validated (parent_fd, leaf)
 *    pair (never issuing SECCOMP_USER_NOTIF_FLAG_CONTINUE on mutating paths).
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <limits.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/openat2.h>
#include <linux/seccomp.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/fsuid.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <unistd.h>
#include <utime.h>

#if defined(__x86_64__)
#define GUARD_AUDIT_ARCH AUDIT_ARCH_X86_64
#elif defined(__aarch64__)
#define GUARD_AUDIT_ARCH AUDIT_ARCH_AARCH64
#else
#error "superviser-git-guard supports x86_64 and aarch64"
#endif

#ifndef SECCOMP_FILTER_FLAG_NEW_LISTENER
#define SECCOMP_FILTER_FLAG_NEW_LISTENER (1UL << 3)
#endif
#ifndef SECCOMP_ADDFD_FLAG_SEND
#define SECCOMP_ADDFD_FLAG_SEND (1UL << 1)
#endif
#ifndef O_TMPFILE
#define O_TMPFILE (020000000 | O_DIRECTORY)
#endif
#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif
#ifndef CLONE_NEWNS
#define CLONE_NEWNS 0x00020000
#endif
#ifndef CLONE_NEWUSER
#define CLONE_NEWUSER 0x10000000
#endif

/* Use `(O_TMPFILE & ~O_DIRECTORY)` so `O_RDONLY | O_DIRECTORY` (e.g. `opendir(".git")`)
 * stays on the zero-overhead in-kernel allow fast path. */
#define PURE_TMPFILE_BIT (O_TMPFILE & ~O_DIRECTORY)
#define WRITE_OPEN_MASK (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC | O_APPEND | PURE_TMPFILE_BIT)
#define MAX_PROTECT_ROOTS 32
#define MAX_PATH_RULES 256
#define MAX_RULE_LEN 512
#define MAX_SYMLINKS 40
#define WORKER_COUNT 8
#define QUEUE_CAP 128

struct path_rule {
    char core[MAX_RULE_LEN];
    bool dir_only;
    bool has_internal_slash;
    bool has_wildcards;
};

static char *g_protect_roots[MAX_PROTECT_ROOTS];
static size_t g_protect_root_lens[MAX_PROTECT_ROOTS];
static size_t g_protect_root_count = 0;

static struct path_rule g_hidden_rules[MAX_PATH_RULES];
static size_t g_hidden_rule_count = 0;

static struct path_rule g_write_protected_rules[MAX_PATH_RULES];
static size_t g_write_protected_rule_count = 0;

static const char *const PROTECTED_CONFIG_PATHS[] = {
    ".gitmodules",
    ".gitattributes",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".mcp.json",
    "opencode.json",
    "opencode.jsonc",
    ".codex/config.toml",
    ".entropy/config.toml",
};

static uid_t g_target_uid = 0;
static gid_t g_target_gid = 0;
static bool g_have_target_id = false;
static int g_notify_fd = -1;
static volatile sig_atomic_t g_child_pid = 0;
static volatile sig_atomic_t g_sigchld = 0;

/* --- UTF-8 decoding & APFS default-ignorable + case-insensitive `.git` matcher --- */

static bool is_apfs_ignorable_codepoint(uint32_t cp) {
    if (cp <= 0x001F || cp == 0x007F) {
        return true;
    }
    if (cp == 0x00AD || cp == 0x034F || cp == 0x061C || cp == 0x3164 || cp == 0xFEFF ||
        cp == 0xFFA0) {
        return true;
    }
    if ((cp >= 0x115F && cp <= 0x1160) || (cp >= 0x17B4 && cp <= 0x17B5) ||
        (cp >= 0x180B && cp <= 0x180F) || (cp >= 0x200B && cp <= 0x200F) ||
        (cp >= 0x202A && cp <= 0x202E) || (cp >= 0x2060 && cp <= 0x206F) ||
        (cp >= 0xFE00 && cp <= 0xFE0F) || (cp >= 0xFFF0 && cp <= 0xFFF8) ||
        (cp >= 0xE0000 && cp <= 0xE0FFF)) {
        return true;
    }
    return false;
}

static size_t decode_utf8(const unsigned char *s, size_t len, uint32_t *out_cp) {
    if (len == 0) {
        *out_cp = 0;
        return 0;
    }
    unsigned char b0 = s[0];
    if (b0 < 0x80) {
        *out_cp = b0;
        return 1;
    }
    if ((b0 & 0xE0) == 0xC0 && len >= 2 && (s[1] & 0xC0) == 0x80) {
        uint32_t cp = ((uint32_t)(b0 & 0x1F) << 6) | (uint32_t)(s[1] & 0x3F);
        if (cp >= 0x80) {
            *out_cp = cp;
            return 2;
        }
    } else if ((b0 & 0xF0) == 0xE0 && len >= 3 && (s[1] & 0xC0) == 0x80 &&
               (s[2] & 0xC0) == 0x80) {
        uint32_t cp = ((uint32_t)(b0 & 0x0F) << 12) | ((uint32_t)(s[1] & 0x3F) << 6) |
                      (uint32_t)(s[2] & 0x3F);
        if (cp >= 0x800) {
            *out_cp = cp;
            return 3;
        }
    } else if ((b0 & 0xF8) == 0xF0 && len >= 4 && (s[1] & 0xC0) == 0x80 &&
               (s[2] & 0xC0) == 0x80 && (s[3] & 0xC0) == 0x80) {
        uint32_t cp = ((uint32_t)(b0 & 0x07) << 18) | ((uint32_t)(s[1] & 0x3F) << 12) |
                      ((uint32_t)(s[2] & 0x3F) << 6) | (uint32_t)(s[3] & 0x3F);
        if (cp >= 0x10000 && cp <= 0x10FFFF) {
            *out_cp = cp;
            return 4;
        }
    }
    /* Invalid UTF-8 byte: preserve as distinct non-ASCII marker so it won't match `.git`. */
    *out_cp = 0xFFFD;
    return 1;
}

static bool is_git_component_n(const char *comp, size_t len) {
    char folded[8];
    size_t n = 0;
    size_t i = 0;
    while (i < len) {
        uint32_t cp = 0;
        size_t adv = decode_utf8((const unsigned char *)(comp + i), len - i, &cp);
        if (adv == 0) {
            break;
        }
        i += adv;
        if (is_apfs_ignorable_codepoint(cp)) {
            continue;
        }
        if (cp >= 'A' && cp <= 'Z') {
            cp = cp - 'A' + 'a';
        }
        if (cp >= 0x80 || n >= 5) {
            return false;
        }
        folded[n++] = (char)cp;
    }
    return n == 4 && memcmp(folded, ".git", 4) == 0;
}

static bool is_under_protect_root(const char *abs_path, size_t *out_root_len) {
    if (!abs_path || abs_path[0] != '/') {
        return false;
    }
    for (size_t i = 0; i < g_protect_root_count; i++) {
        size_t rlen = g_protect_root_lens[i];
        if (rlen == 1 && g_protect_roots[i][0] == '/') {
            if (out_root_len) *out_root_len = 1;
            return true;
        }
        if (strncmp(abs_path, g_protect_roots[i], rlen) == 0 &&
            (abs_path[rlen] == '\0' || abs_path[rlen] == '/')) {
            if (out_root_len) *out_root_len = rlen;
            return true;
        }
    }
    return false;
}

/* Returns true if `abs_path` is inside a protected root and contains any `.git` component. */
static bool is_protected_git_path(const char *abs_path) {
    size_t rlen = 0;
    if (!is_under_protect_root(abs_path, &rlen)) {
        return false;
    }
    const char *p = abs_path + rlen;
    while (*p != '\0') {
        while (*p == '/') p++;
        if (*p == '\0') break;
        const char *start = p;
        while (*p != '\0' && *p != '/') p++;
        if (is_git_component_n(start, (size_t)(p - start))) {
            return true;
        }
    }
    return false;
}

static bool fold_apfs_rel_path(const char *rel, char *out, size_t cap) {
    size_t len = strlen(rel);
    size_t i = 0;
    size_t n = 0;
    bool prev_slash = true;
    while (i < len) {
        uint32_t cp = 0;
        size_t adv = decode_utf8((const unsigned char *)(rel + i), len - i, &cp);
        if (adv == 0) {
            break;
        }
        if (is_apfs_ignorable_codepoint(cp)) {
            i += adv;
            continue;
        }
        if (cp == '/') {
            if (!prev_slash) {
                if (n + 1 >= cap) return false;
                out[n++] = '/';
                prev_slash = true;
            }
            i += adv;
            continue;
        }
        prev_slash = false;
        if (cp >= 'A' && cp <= 'Z') {
            if (n + 1 >= cap) return false;
            out[n++] = (char)(cp - 'A' + 'a');
        } else if (cp < 0x80) {
            if (n + 1 >= cap) return false;
            out[n++] = (char)cp;
        } else {
            if (n + adv >= cap) return false;
            memcpy(out + n, rel + i, adv);
            n += adv;
        }
        i += adv;
    }
    while (n > 0 && out[n - 1] == '/') {
        n--;
    }
    out[n] = '\0';
    return true;
}

static const char *protect_root_rel_path(const char *abs_path) {
    size_t rlen = 0;
    if (!is_under_protect_root(abs_path, &rlen)) {
        return NULL;
    }
    const char *rel = abs_path + rlen;
    while (*rel == '/') {
        rel++;
    }
    /* Under `/folders/<name>/<rel>`, match rules relative to each mounted shared folder. */
    if (rlen == 8 && memcmp(abs_path, "/folders", 8) == 0) {
        const char *slash = strchr(rel, '/');
        if (!slash) {
            return "";
        }
        rel = slash + 1;
        while (*rel == '/') {
            rel++;
        }
    }
    return rel;
}

enum glob_tok_kind {
    GTOK_LIT,
    GTOK_ANY,
    GTOK_STAR,
    GTOK_DSTAR,
    GTOK_DSTAR_SLASH,
};

struct glob_tok {
    enum glob_tok_kind kind;
    unsigned char ch;
};

// Iterative O(|p| * |t|) glob matcher matching `*`, `**`, `**/`, and `?`.
static bool c_glob_match_n(const char *pat, const char *text, size_t tlen) {
    if (tlen > PATH_MAX) {
        return false;
    }
    struct glob_tok toks[MAX_RULE_LEN];
    size_t ntoks = 0;
    size_t pi = 0;
    size_t plen = strlen(pat);
    while (pi < plen && ntoks < MAX_RULE_LEN) {
        unsigned char c = (unsigned char)pat[pi];
        if (c == '*') {
            if (pi + 1 < plen && pat[pi + 1] == '*') {
                pi += 2;
                while (pi < plen && pat[pi] == '*') {
                    pi++;
                }
                if (pi < plen && pat[pi] == '/') {
                    toks[ntoks++] = (struct glob_tok){ .kind = GTOK_DSTAR_SLASH, .ch = 0 };
                    pi++;
                } else {
                    toks[ntoks++] = (struct glob_tok){ .kind = GTOK_DSTAR, .ch = 0 };
                }
            } else {
                toks[ntoks++] = (struct glob_tok){ .kind = GTOK_STAR, .ch = 0 };
                pi++;
            }
        } else if (c == '?') {
            toks[ntoks++] = (struct glob_tok){ .kind = GTOK_ANY, .ch = 0 };
            pi++;
        } else {
            toks[ntoks++] = (struct glob_tok){ .kind = GTOK_LIT, .ch = c };
            pi++;
        }
    }

    bool dp_a[PATH_MAX + 1];
    bool dp_b[PATH_MAX + 1];
    bool *dp = dp_a;
    bool *next = dp_b;
    memset(dp, 0, tlen + 1);
    dp[0] = true;

    for (size_t k = 0; k < ntoks; k++) {
        memset(next, 0, tlen + 1);
        bool any = false;
        switch (toks[k].kind) {
            case GTOK_LIT:
                for (size_t j = 0; j < tlen; j++) {
                    if (dp[j] && (unsigned char)text[j] == toks[k].ch) {
                        next[j + 1] = true;
                        any = true;
                    }
                }
                break;
            case GTOK_ANY:
                for (size_t j = 0; j < tlen; j++) {
                    if (dp[j] && text[j] != '/') {
                        next[j + 1] = true;
                        any = true;
                    }
                }
                break;
            case GTOK_STAR: {
                bool active = false;
                for (size_t j = 0; j <= tlen; j++) {
                    if (dp[j]) active = true;
                    if (active) {
                        next[j] = true;
                        any = true;
                    }
                    if (j < tlen && text[j] == '/') active = false;
                }
                break;
            }
            case GTOK_DSTAR: {
                bool active = false;
                for (size_t j = 0; j <= tlen; j++) {
                    if (dp[j]) active = true;
                    if (active) {
                        next[j] = true;
                        any = true;
                    }
                }
                break;
            }
            case GTOK_DSTAR_SLASH: {
                bool active = false;
                for (size_t j = 0; j <= tlen; j++) {
                    if (dp[j]) {
                        active = true;
                        next[j] = true;
                        any = true;
                    }
                    if (active && j < tlen && text[j] == '/') {
                        next[j + 1] = true;
                        any = true;
                    }
                }
                break;
            }
        }
        bool *tmp = dp;
        dp = next;
        next = tmp;
        if (!any) {
            return false;
        }
    }
    return dp[tlen];
}

static bool rule_matches_exact_or_child(
    const struct path_rule *rule,
    const char *text,
    size_t tlen
) {
    if (c_glob_match_n(rule->core, text, tlen)) {
        return true;
    }
    if (rule->dir_only || !rule->has_wildcards) {
        for (size_t i = 0; i < tlen; i++) {
            if (text[i] == '/' && c_glob_match_n(rule->core, text, i)) {
                return true;
            }
        }
    }
    return false;
}

static bool rule_matches_folded_rel(const struct path_rule *rule, const char *folded) {
    size_t len = strlen(folded);
    if (len == 0) {
        return false;
    }
    if (rule->has_internal_slash) {
        return rule_matches_exact_or_child(rule, folded, len);
    }
    if (rule_matches_exact_or_child(rule, folded, len)) {
        return true;
    }
    for (size_t i = 0; i < len; i++) {
        if (folded[i] == '/' && i + 1 < len) {
            if (rule_matches_exact_or_child(rule, folded + i + 1, len - (i + 1))) {
                return true;
            }
        }
    }
    return false;
}

static bool is_protected_config_folded(const char *folded) {
    if (folded[0] == '\0') {
        return false;
    }
    size_t count = sizeof(PROTECTED_CONFIG_PATHS) / sizeof(PROTECTED_CONFIG_PATHS[0]);
    for (size_t i = 0; i < count; i++) {
        const char *p = PROTECTED_CONFIG_PATHS[i];
        size_t plen = strlen(p);
        if (strncmp(folded, p, plen) == 0 && (folded[plen] == '\0' || folded[plen] == '/')) {
            return true;
        }
    }
    return false;
}

static bool is_hidden_path(const char *abs_path) {
    if (g_hidden_rule_count == 0) {
        return false;
    }
    const char *rel = protect_root_rel_path(abs_path);
    if (!rel || rel[0] == '\0') {
        return false;
    }
    char folded[PATH_MAX];
    if (!fold_apfs_rel_path(rel, folded, sizeof(folded))) {
        return true;
    }
    for (size_t i = 0; i < g_hidden_rule_count; i++) {
        if (rule_matches_folded_rel(&g_hidden_rules[i], folded)) {
            return true;
        }
    }
    return false;
}

static bool is_write_denied_path(const char *abs_path) {
    if (is_protected_git_path(abs_path)) {
        return true;
    }
    const char *rel = protect_root_rel_path(abs_path);
    if (!rel || rel[0] == '\0') {
        return false;
    }
    char folded[PATH_MAX];
    if (!fold_apfs_rel_path(rel, folded, sizeof(folded))) {
        return true;
    }
    if (is_protected_config_folded(folded)) {
        return true;
    }
    for (size_t i = 0; i < g_hidden_rule_count; i++) {
        if (rule_matches_folded_rel(&g_hidden_rules[i], folded)) {
            return true;
        }
    }
    for (size_t i = 0; i < g_write_protected_rule_count; i++) {
        if (rule_matches_folded_rel(&g_write_protected_rules[i], folded)) {
            return true;
        }
    }
    return false;
}

static bool is_path_denied(const char *abs_path, bool is_write) {
    return is_write ? is_write_denied_path(abs_path) : is_hidden_path(abs_path);
}

static bool rule_is_rename_ancestor(
    const struct path_rule *rule,
    const char *folded,
    size_t flen
) {
    if (!rule->has_internal_slash) {
        return false;
    }
    const char *core = rule->core;
    size_t clen = strlen(core);
    for (size_t k = 1; k < clen; k++) {
        if (core[k] == '/') {
            // Find the start of the final segment in core[0..k].
            size_t seg_start = k;
            while (seg_start > 0 && core[seg_start - 1] != '/') {
                seg_start--;
            }
            // Skip prefixes whose final segment contains `**` (e.g. `**`, `***`, `src/**`),
            // which would otherwise match and block every file/directory rename across the
            // entire workspace or subtree. Concrete prefixes after `**/` (e.g. `**/fixtures`
            // from `**/fixtures/key.json`) are still checked via `c_glob_match_n`.
            bool has_globstar = false;
            for (size_t j = seg_start; j + 1 < k; j++) {
                if (core[j] == '*' && core[j + 1] == '*') {
                    has_globstar = true;
                    break;
                }
            }
            if (has_globstar) {
                continue;
            }
            if (k >= PATH_MAX) {
                return true;
            }
            char prefix[PATH_MAX];
            memcpy(prefix, core, k);
            prefix[k] = '\0';
            if (c_glob_match_n(prefix, folded, flen)) {
                return true;
            }
        }
    }
    return false;
}

static bool is_protected_rename_ancestor(const char *abs_path) {
    const char *rel = protect_root_rel_path(abs_path);
    if (!rel || rel[0] == '\0') {
        return false;
    }
    char folded[PATH_MAX];
    if (!fold_apfs_rel_path(rel, folded, sizeof(folded))) {
        return true;
    }
    size_t flen = strlen(folded);
    if (flen == 0) {
        return false;
    }
    size_t count = sizeof(PROTECTED_CONFIG_PATHS) / sizeof(PROTECTED_CONFIG_PATHS[0]);
    for (size_t i = 0; i < count; i++) {
        const char *p = PROTECTED_CONFIG_PATHS[i];
        if (strncmp(p, folded, flen) == 0 && p[flen] == '/') {
            return true;
        }
    }
    for (size_t i = 0; i < g_hidden_rule_count; i++) {
        if (rule_is_rename_ancestor(&g_hidden_rules[i], folded, flen)) {
            return true;
        }
    }
    for (size_t i = 0; i < g_write_protected_rule_count; i++) {
        if (rule_is_rename_ancestor(&g_write_protected_rules[i], folded, flen)) {
            return true;
        }
    }
    return false;
}

static bool join_path(const char *dir, const char *comp, char *out, size_t cap) {
    int n;
    if (strcmp(dir, "/") == 0) {
        n = snprintf(out, cap, "/%s", comp);
    } else {
        n = snprintf(out, cap, "%s/%s", dir, comp);
    }
    return n > 0 && (size_t)n < cap;
}

static int hex_nibble(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return 10 + (c - 'a');
    if (c >= 'A' && c <= 'F') return 10 + (c - 'A');
    return -1;
}

static void add_path_rule_raw(
    struct path_rule *rules,
    size_t *count,
    const char *raw,
    size_t raw_len
) {
    if (*count >= MAX_PATH_RULES || raw_len == 0) {
        return;
    }
    char decoded[MAX_RULE_LEN];
    size_t dlen = 0;
    for (size_t i = 0; i < raw_len; i++) {
        unsigned char b = (unsigned char)raw[i];
        if (b == '%' && i + 2 < raw_len) {
            int hi = hex_nibble(raw[i + 1]);
            int lo = hex_nibble(raw[i + 2]);
            if (hi >= 0 && lo >= 0) {
                b = (unsigned char)((hi << 4) | lo);
                i += 2;
            }
        }
        if (b == '\0' || b == '\n' || b == '\r') {
            return;
        }
        if (b == '\\') {
            b = '/';
        }
        if (dlen + 1 >= sizeof(decoded)) {
            return;
        }
        decoded[dlen++] = (char)b;
    }
    decoded[dlen] = '\0';
    bool dir_only = (dlen > 0 && decoded[dlen - 1] == '/');

    const char *p = decoded;
    while (*p) {
        while (*p == '/') p++;
        if (*p == '\0') break;
        const char *end = p;
        while (*end && *end != '/') end++;
        if ((size_t)(end - p) == 2 && p[0] == '.' && p[1] == '.') {
            return;
        }
        p = end;
    }

    struct path_rule r;
    memset(&r, 0, sizeof(r));
    if (!fold_apfs_rel_path(decoded, r.core, sizeof(r.core)) || r.core[0] == '\0') {
        return;
    }
    r.dir_only = dir_only;
    r.has_internal_slash = (strchr(r.core, '/') != NULL);
    r.has_wildcards = (strchr(r.core, '*') != NULL || strchr(r.core, '?') != NULL);
    rules[(*count)++] = r;
}

static void load_rules_from_csv(struct path_rule *rules, size_t *count, const char *csv) {
    if (!csv || csv[0] == '\0') {
        return;
    }
    const char *p = csv;
    while (*p) {
        const char *comma = strchr(p, ',');
        size_t seg_len = comma ? (size_t)(comma - p) : strlen(p);
        if (seg_len > 0) {
            add_path_rule_raw(rules, count, p, seg_len);
        }
        if (!comma) {
            break;
        }
        p = comma + 1;
    }
}

/* --- Tracee inspection helpers --- */

static bool notif_valid(uint64_t id) {
    return ioctl(g_notify_fd, SECCOMP_IOCTL_NOTIF_ID_VALID, &id) == 0;
}

static int read_tracee_mem(pid_t pid, uint64_t id, uint64_t remote_addr, void *buf, size_t len) {
    if (remote_addr == 0) {
        return -EFAULT;
    }
    struct iovec local = { .iov_base = buf, .iov_len = len };
    struct iovec remote = { .iov_base = (void *)(uintptr_t)remote_addr, .iov_len = len };
    ssize_t n = process_vm_readv(pid, &local, 1, &remote, 1, 0);
    if (n < 0) {
        return -errno;
    }
    if ((size_t)n != len) {
        return -EFAULT;
    }
    if (!notif_valid(id)) {
        return -ENOENT;
    }
    return 0;
}

static int read_tracee_path(pid_t pid, uint64_t id, uint64_t remote_addr, char *out, size_t cap) {
    if (remote_addr == 0) {
        return -EFAULT;
    }
    size_t offset = 0;
    while (offset < cap) {
        size_t page_rem = 4096 - ((remote_addr + offset) & 4095);
        size_t chunk = cap - offset;
        if (chunk > page_rem) chunk = page_rem;
        if (chunk > 256) chunk = 256;
        struct iovec local = { .iov_base = out + offset, .iov_len = chunk };
        struct iovec remote = { .iov_base = (void *)(uintptr_t)(remote_addr + offset), .iov_len = chunk };
        ssize_t n = process_vm_readv(pid, &local, 1, &remote, 1, 0);
        if (n <= 0) {
            if (offset > 0) {
                /* Earlier bytes were readable; check if NUL already found. */
                return -EFAULT;
            }
            return n < 0 ? -errno : -EFAULT;
        }
        void *nul = memchr(out + offset, '\0', (size_t)n);
        if (nul != NULL) {
            if (!notif_valid(id)) {
                return -ENOENT;
            }
            return 0;
        }
        offset += (size_t)n;
    }
    return -ENAMETOOLONG;
}

static mode_t read_tracee_umask(pid_t pid) {
    char proc_path[64];
    snprintf(proc_path, sizeof(proc_path), "/proc/%d/status", pid);
    FILE *f = fopen(proc_path, "r");
    if (!f) {
        return 0022;
    }
    mode_t mask = 0022;
    char line[256];
    while (fgets(line, sizeof(line), f)) {
        if (strncmp(line, "Umask:", 6) == 0) {
            unsigned int val = 0;
            if (sscanf(line + 6, "%o", &val) == 1) {
                mask = (mode_t)(val & 0777);
            }
            break;
        }
    }
    fclose(f);
    return mask;
}

static int read_fd_path(int fd, char *buf, size_t cap) {
    char link_path[64];
    snprintf(link_path, sizeof(link_path), "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link_path, buf, cap - 1);
    if (n < 0) {
        return -errno;
    }
    if ((size_t)n >= cap - 1) {
        return -ENAMETOOLONG;
    }
    buf[n] = '\0';
    return 0;
}

static int open_tracee_base_fd(pid_t pid, uint64_t id, int dirfd, bool allow_empty_non_dir) {
    char proc_path[96];
    if (dirfd == AT_FDCWD) {
        snprintf(proc_path, sizeof(proc_path), "/proc/%d/cwd", pid);
    } else if (dirfd >= 0) {
        snprintf(proc_path, sizeof(proc_path), "/proc/%d/fd/%d", pid, dirfd);
    } else {
        return -EBADF;
    }
    int flags = O_PATH | O_CLOEXEC;
    if (!allow_empty_non_dir) {
        flags |= O_DIRECTORY;
    }
    int fd = open(proc_path, flags);
    if (fd < 0) {
        int e = errno;
        if (e == ENOENT && dirfd >= 0) {
            return -EBADF;
        }
        return -e;
    }
    if (!notif_valid(id)) {
        close(fd);
        return -ENOENT;
    }
    return fd;
}

/*
 * Safe step-by-step path resolver.
 *
 * Resolves `raw_path` relative to `dirfd` (or `/`) in tracee `pid`, following
 * symlinks in intermediate directories (and optionally in the leaf when
 * `follow_leaf_symlink` is true). Rewrites `/proc/self` and `/proc/thread-self`
 * to `/proc/<pid>` so `/dev/stdout`, `/dev/fd/N`, etc. resolve to the tracee.
 *
 * Returns 0 on success with:
 *   - `*out_parent_fd`: open `O_PATH | O_DIRECTORY | O_CLOEXEC` fd for the parent directory
 *   - `out_leaf`: single validated path component (no `/`, guaranteed not `.git` under protect_roots)
 *   - `*out_is_self_dir`: true if the resolved target itself is a directory (e.g. `.` or `/`)
 *                         in which case `*out_parent_fd` is the target dir and `out_leaf` is `"."`
 *
 * Returns `-EACCES` if ANY resolved prefix or final leaf enters or touches a `.git`
 * component under any protected root.
 */
static int resolve_safe_target(
    pid_t pid,
    uint64_t id,
    int dirfd,
    const char *raw_path,
    bool is_write,
    bool follow_leaf_symlink,
    bool require_existing_leaf,
    int *out_parent_fd,
    char *out_leaf,
    size_t leaf_cap,
    bool *out_is_self_dir,
    bool *out_is_proc_fd
) {
    if (out_is_proc_fd) *out_is_proc_fd = false;
    if (!raw_path || raw_path[0] == '\0') {
        return -ENOENT;
    }

    char remaining[PATH_MAX * 2];
    if (strlen(raw_path) >= sizeof(remaining)) {
        return -ENAMETOOLONG;
    }
    strcpy(remaining, raw_path);

    int cur_fd = -1;
    if (remaining[0] == '/') {
        cur_fd = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
        if (cur_fd < 0) return -errno;
    } else {
        cur_fd = open_tracee_base_fd(pid, id, dirfd, false);
        if (cur_fd < 0) return cur_fd;
    }

    int symlinks_followed = 0;
    char cur_path[PATH_MAX];
    if (read_fd_path(cur_fd, cur_path, sizeof(cur_path)) < 0) {
        close(cur_fd);
        return -EACCES;
    }
    if (is_path_denied(cur_path, is_write)) {
        close(cur_fd);
        return -EACCES;
    }

    char *cursor = remaining;
    for (;;) {
        while (*cursor == '/') cursor++;
        if (*cursor == '\0') {
            /* Resolved directly to `cur_fd` itself (e.g. `/` or `dir/.`). */
            if (read_fd_path(cur_fd, cur_path, sizeof(cur_path)) < 0 ||
                is_path_denied(cur_path, is_write)) {
                close(cur_fd);
                return -EACCES;
            }
            *out_parent_fd = cur_fd;
            snprintf(out_leaf, leaf_cap, ".");
            if (out_is_self_dir) *out_is_self_dir = true;
            return 0;
        }

        char *sep = strchr(cursor, '/');
        bool has_more = false;
        size_t comp_len = 0;
        if (sep) {
            comp_len = (size_t)(sep - cursor);
            char *after = sep;
            while (*after == '/') after++;
            has_more = (*after != '\0');
        } else {
            comp_len = strlen(cursor);
        }

        if (comp_len >= NAME_MAX + 1) {
            close(cur_fd);
            return -ENAMETOOLONG;
        }

        char comp[NAME_MAX + 1];
        memcpy(comp, cursor, comp_len);
        comp[comp_len] = '\0';

        /* Check `cur_path` + `comp` before traversing or returning it. */
        if (read_fd_path(cur_fd, cur_path, sizeof(cur_path)) < 0) {
            close(cur_fd);
            return -EACCES;
        }
        if (is_path_denied(cur_path, is_write)) {
            close(cur_fd);
            return -EACCES;
        }
        if (strcmp(comp, ".") != 0 && strcmp(comp, "..") != 0) {
            char candidate[PATH_MAX];
            if (!join_path(cur_path, comp, candidate, sizeof(candidate))) {
                close(cur_fd);
                return -ENAMETOOLONG;
            }
            if (is_path_denied(candidate, is_write)) {
                close(cur_fd);
                return -EACCES;
            }
        }

        /* Rewrite `/proc/self` and `/proc/thread-self` to `/proc/<pid>`. */
        if (strcmp(cur_path, "/proc") == 0 &&
            (strcmp(comp, "self") == 0 || strcmp(comp, "thread-self") == 0)) {
            snprintf(comp, sizeof(comp), "%d", pid);
            comp_len = strlen(comp);
        }

        if (strcmp(comp, ".") == 0) {
            if (!has_more) {
                *out_parent_fd = cur_fd;
                snprintf(out_leaf, leaf_cap, ".");
                if (out_is_self_dir) *out_is_self_dir = true;
                return 0;
            }
            cursor = sep + 1;
            continue;
        }

        if (strcmp(comp, "..") == 0) {
            int next_fd = openat(cur_fd, "..", O_PATH | O_DIRECTORY | O_CLOEXEC);
            if (next_fd < 0) {
                int e = errno;
                close(cur_fd);
                return -e;
            }
            close(cur_fd);
            cur_fd = next_fd;
            if (!has_more) {
                if (read_fd_path(cur_fd, cur_path, sizeof(cur_path)) < 0 ||
                    is_path_denied(cur_path, is_write)) {
                    close(cur_fd);
                    return -EACCES;
                }
                *out_parent_fd = cur_fd;
                snprintf(out_leaf, leaf_cap, ".");
                if (out_is_self_dir) *out_is_self_dir = true;
                return 0;
            }
            cursor = sep + 1;
            continue;
        }

        /* Handle Linux `/proc/<pid>/fd/<N>` magic symlinks (such as `/dev/stdout`, `/dev/fd/N`):
         * check that the target is not a protected path, then return `(cur_fd, comp)`
         * without splicing pseudo-paths like `pipe:[...]` or `socket:[...]`. */
        if (!has_more) {
            char proc_fd_prefix[64];
            snprintf(proc_fd_prefix, sizeof(proc_fd_prefix), "/proc/%d/fd", pid);
            if (strcmp(cur_path, proc_fd_prefix) == 0) {
                char target[PATH_MAX];
                ssize_t slen = readlinkat(cur_fd, comp, target, sizeof(target) - 1);
                if (slen >= 0) {
                    target[slen] = '\0';
                    if (target[0] == '/' && is_path_denied(target, is_write)) {
                        close(cur_fd);
                        return -EACCES;
                    }
                    *out_parent_fd = cur_fd;
                    if (comp_len >= leaf_cap) {
                        close(cur_fd);
                        return -ENAMETOOLONG;
                    }
                    memcpy(out_leaf, comp, comp_len + 1);
                    if (out_is_self_dir) *out_is_self_dir = false;
                    if (out_is_proc_fd) *out_is_proc_fd = true;
                    return 0;
                }
            }
        }

        bool must_follow = has_more || follow_leaf_symlink;
        if (must_follow) {
            char target[PATH_MAX];
            ssize_t slen = readlinkat(cur_fd, comp, target, sizeof(target) - 1);
            if (slen >= 0) {
                target[slen] = '\0';
                if (++symlinks_followed > MAX_SYMLINKS) {
                    close(cur_fd);
                    return -ELOOP;
                }
                /* Splice symlink target + remaining tail into a new buffer. */
                const char *tail = (sep != NULL) ? sep : "";
                char next_buf[PATH_MAX * 2];
                if (strlen(target) + strlen(tail) + 1 >= sizeof(next_buf)) {
                    close(cur_fd);
                    return -ENAMETOOLONG;
                }
                snprintf(next_buf, sizeof(next_buf), "%s%s", target, tail);
                strcpy(remaining, next_buf);
                cursor = remaining;
                if (remaining[0] == '/') {
                    int root_fd = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
                    if (root_fd < 0) {
                        int e = errno;
                        close(cur_fd);
                        return -e;
                    }
                    close(cur_fd);
                    cur_fd = root_fd;
                }
                continue;
            }
            if (errno != EINVAL && errno != ENOENT) {
                int e = errno;
                close(cur_fd);
                return -e;
            }
            if (errno == ENOENT && (has_more || require_existing_leaf)) {
                close(cur_fd);
                return -ENOENT;
            }
        }

        if (has_more) {
            int next_fd = openat(cur_fd, comp, O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
            if (next_fd < 0) {
                int e = errno;
                close(cur_fd);
                return -e;
            }
            close(cur_fd);
            cur_fd = next_fd;
            cursor = sep + 1;
            continue;
        }

        /* Final leaf component! Verify `cur_fd` path one more time. */
        if (read_fd_path(cur_fd, cur_path, sizeof(cur_path)) < 0) {
            close(cur_fd);
            return -EACCES;
        }
        char final_candidate[PATH_MAX];
        if (!join_path(cur_path, comp, final_candidate, sizeof(final_candidate))) {
            close(cur_fd);
            return -ENAMETOOLONG;
        }
        if (is_path_denied(cur_path, is_write) || is_path_denied(final_candidate, is_write)) {
            close(cur_fd);
            return -EACCES;
        }
        /* Handle trailing slash (e.g. `mkdir("foo/")`): strip trailing slashes already done,
         * but if the raw path ended with `/` and leaf exists as a dir, return parent+leaf cleanly. */
        *out_parent_fd = cur_fd;
        if (comp_len >= leaf_cap) {
            close(cur_fd);
            return -ENAMETOOLONG;
        }
        memcpy(out_leaf, comp, comp_len + 1);
        if (out_is_self_dir) *out_is_self_dir = false;
        return 0;
    }
}

/* --- Syscall handlers executed by worker threads under target fsuid/fsgid --- */

static bool set_worker_fs_ids(void) {
    if (!g_have_target_id) {
        return true;
    }
    (void)setfsgid(g_target_gid);
    (void)setfsuid(g_target_uid);
    /* setfsuid/setfsgid return the previous ID and do not reliably set errno on failure;
     * query with -1 to confirm the active fsuid/fsgid actually switched. */
    gid_t cur_gid = (gid_t)setfsgid((gid_t)-1);
    uid_t cur_uid = (uid_t)setfsuid((uid_t)-1);
    return cur_uid == g_target_uid && cur_gid == g_target_gid;
}

static void reply_notif(uint64_t id, int64_t val, int32_t err, uint32_t flags) {
    struct seccomp_notif_resp resp;
    memset(&resp, 0, sizeof(resp));
    resp.id = id;
    resp.val = val;
    resp.error = err;
    resp.flags = flags;
    (void)ioctl(g_notify_fd, SECCOMP_IOCTL_NOTIF_SEND, &resp);
}

static void handle_open_common(
    pid_t pid,
    uint64_t id,
    int dirfd,
    uint64_t path_addr,
    uint64_t flags,
    uint64_t mode,
    uint64_t resolve_flags
) {
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) {
        reply_notif(id, 0, rc, 0);
        return;
    }

    bool is_write = (flags & WRITE_OPEN_MASK) != 0;
    bool follow_leaf = ((flags & O_NOFOLLOW) == 0) &&
                       !((flags & O_CREAT) && (flags & O_EXCL));
    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    bool is_proc_fd = false;
    rc = resolve_safe_target(pid, id, dirfd, raw_path, is_write, follow_leaf, false, &parent_fd, leaf, sizeof(leaf), &is_self, &is_proc_fd);
    if (rc < 0) {
        reply_notif(id, 0, rc, 0);
        return;
    }

    /* Check if raw_path ended with `/` (caller requires directory). */
    size_t rlen = strlen(raw_path);
    int open_flags = (int)(flags & ~(uint64_t)O_CLOEXEC);
    if (rlen > 0 && raw_path[rlen - 1] == '/') {
        open_flags |= O_DIRECTORY;
    }
    /* Because we already resolved symlinks up to the final component (unless O_NOFOLLOW or
     * O_CREAT|O_EXCL), force O_NOFOLLOW on the actual openat so a racing symlink swap to `.git`
     * fails with ELOOP instead of escaping! (Skip O_NOFOLLOW for `/proc/<pid>/fd/<N>` magic links.)
     * For `/proc/<pid>/fd/<N>` opens with `O_TRUNC`, strip `O_TRUNC` until after validating the
     * opened fd's real path so a racing `dup2` cannot truncate a `.git` file before rejection. */
    bool defer_trunc = false;
    if (!is_proc_fd) {
        open_flags |= O_NOFOLLOW;
    } else if (open_flags & O_TRUNC) {
        open_flags &= ~O_TRUNC;
        defer_trunc = true;
    }
    open_flags |= O_CLOEXEC;

    mode_t eff_mode = 0;
    if (open_flags & (O_CREAT | O_TMPFILE)) {
        mode_t um = read_tracee_umask(pid);
        eff_mode = (mode_t)(mode & 07777) & ~um;
    }

    int opened_fd = -1;
    if (resolve_flags != 0) {
        struct open_how how;
        memset(&how, 0, sizeof(how));
        how.flags = (uint64_t)(unsigned int)open_flags;
        how.mode = (open_flags & (O_CREAT | O_TMPFILE)) ? (uint64_t)eff_mode : 0;
        how.resolve = resolve_flags;
        opened_fd = (int)syscall(SYS_openat2, parent_fd, leaf, &how, sizeof(how));
    } else {
        opened_fd = openat(parent_fd, leaf, open_flags, eff_mode);
    }
    int saved_errno = errno;
    close(parent_fd);

    if (opened_fd < 0) {
        reply_notif(id, 0, -saved_errno, 0);
        return;
    }

    /* Double-check the opened fd's real path via /proc/self/fd before truncating or injecting. */
    char final_path[PATH_MAX];
    if (read_fd_path(opened_fd, final_path, sizeof(final_path)) < 0 ||
        is_path_denied(final_path, is_write)) {
        close(opened_fd);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }

    if (defer_trunc) {
        if (ftruncate(opened_fd, 0) < 0 && errno != EINVAL) {
            int te = errno;
            close(opened_fd);
            reply_notif(id, 0, -te, 0);
            return;
        }
    }

    struct seccomp_notif_addfd addfd;
    memset(&addfd, 0, sizeof(addfd));
    addfd.id = id;
    addfd.flags = SECCOMP_ADDFD_FLAG_SEND;
    addfd.srcfd = (uint32_t)opened_fd;
    addfd.newfd_flags = (flags & O_CLOEXEC) ? O_CLOEXEC : 0;
    int injected = ioctl(g_notify_fd, SECCOMP_IOCTL_NOTIF_ADDFD, &addfd);
    int add_err = errno;
    close(opened_fd);
    if (injected < 0 && add_err != ENOENT) {
        reply_notif(id, 0, -add_err, 0);
    }
}

static void handle_mkdir(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, uint64_t mode) {
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, dirfd, raw_path, true, false, false, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    if (is_self) {
        close(parent_fd);
        reply_notif(id, 0, -EEXIST, 0);
        return;
    }
    mode_t um = read_tracee_umask(pid);
    mode_t eff_mode = (mode_t)(mode & 07777) & ~um;
    int r = mkdirat(parent_fd, leaf, eff_mode);
    int e = errno;
    close(parent_fd);
    reply_notif(id, r == 0 ? 0 : 0, r == 0 ? 0 : -e, 0);
}

static void handle_mknod(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, uint64_t mode, uint64_t dev) {
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, dirfd, raw_path, true, false, false, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    if (is_self) {
        close(parent_fd);
        reply_notif(id, 0, -EEXIST, 0);
        return;
    }
    mode_t um = read_tracee_umask(pid);
    mode_t eff_mode = ((mode_t)mode & ~07777) | (((mode_t)mode & 07777) & ~um);
    int r = mknodat(parent_fd, leaf, eff_mode, (dev_t)dev);
    int e = errno;
    close(parent_fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_unlink(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, int flags) {
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, dirfd, raw_path, true, false, false, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    if (is_self) {
        close(parent_fd);
        reply_notif(id, 0, (flags & AT_REMOVEDIR) ? -EBUSY : -EISDIR, 0);
        return;
    }
    char dir_path[PATH_MAX], full_path[PATH_MAX];
    if (read_fd_path(parent_fd, dir_path, sizeof(dir_path)) < 0 ||
        !join_path(dir_path, leaf, full_path, sizeof(full_path)) ||
        is_protected_rename_ancestor(full_path)) {
        close(parent_fd);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    int r = unlinkat(parent_fd, leaf, flags);
    int e = errno;
    close(parent_fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_rename(
    pid_t pid,
    uint64_t id,
    int olddirfd,
    uint64_t oldpath_addr,
    int newdirfd,
    uint64_t newpath_addr,
    unsigned int flags
) {
    char old_raw[PATH_MAX], new_raw[PATH_MAX];
    int rc = read_tracee_path(pid, id, oldpath_addr, old_raw, sizeof(old_raw));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    rc = read_tracee_path(pid, id, newpath_addr, new_raw, sizeof(new_raw));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    int old_parent = -1, new_parent = -1;
    char old_leaf[NAME_MAX + 1], new_leaf[NAME_MAX + 1];
    bool old_self = false, new_self = false;
    rc = resolve_safe_target(pid, id, olddirfd, old_raw, true, false, true, &old_parent, old_leaf, sizeof(old_leaf), &old_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    rc = resolve_safe_target(pid, id, newdirfd, new_raw, true, false, false, &new_parent, new_leaf, sizeof(new_leaf), &new_self, NULL);
    if (rc < 0) {
        close(old_parent);
        reply_notif(id, 0, rc, 0);
        return;
    }
    if (old_self || new_self) {
        close(old_parent);
        close(new_parent);
        reply_notif(id, 0, -EBUSY, 0);
        return;
    }
    char old_dir_path[PATH_MAX], new_dir_path[PATH_MAX];
    char old_full[PATH_MAX], new_full[PATH_MAX];
    if (read_fd_path(old_parent, old_dir_path, sizeof(old_dir_path)) < 0 ||
        read_fd_path(new_parent, new_dir_path, sizeof(new_dir_path)) < 0 ||
        !join_path(old_dir_path, old_leaf, old_full, sizeof(old_full)) ||
        !join_path(new_dir_path, new_leaf, new_full, sizeof(new_full)) ||
        is_protected_rename_ancestor(old_full) ||
        is_protected_rename_ancestor(new_full)) {
        close(old_parent);
        close(new_parent);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    int r = (int)syscall(SYS_renameat2, old_parent, old_leaf, new_parent, new_leaf, flags);
    int e = errno;
    close(old_parent);
    close(new_parent);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_link(
    pid_t pid,
    uint64_t id,
    int olddirfd,
    uint64_t oldpath_addr,
    int newdirfd,
    uint64_t newpath_addr,
    int flags
) {
    char old_raw[PATH_MAX], new_raw[PATH_MAX];
    int rc = read_tracee_path(pid, id, oldpath_addr, old_raw, sizeof(old_raw));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    rc = read_tracee_path(pid, id, newpath_addr, new_raw, sizeof(new_raw));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    bool follow_old = (flags & AT_SYMLINK_FOLLOW) != 0;
    int old_parent = -1, new_parent = -1;
    char old_leaf[NAME_MAX + 1], new_leaf[NAME_MAX + 1];
    bool old_self = false, new_self = false;

    if ((flags & AT_EMPTY_PATH) && old_raw[0] == '\0') {
        int fd = open_tracee_base_fd(pid, id, olddirfd, true);
        if (fd < 0) { reply_notif(id, 0, fd, 0); return; }
        char fd_path[PATH_MAX];
        if (read_fd_path(fd, fd_path, sizeof(fd_path)) < 0 || is_path_denied(fd_path, true)) {
            close(fd);
            reply_notif(id, 0, -EACCES, 0);
            return;
        }
        rc = resolve_safe_target(pid, id, newdirfd, new_raw, true, false, false, &new_parent, new_leaf, sizeof(new_leaf), &new_self, NULL);
        if (rc < 0) {
            close(fd);
            reply_notif(id, 0, rc, 0);
            return;
        }
        char new_dir_path[PATH_MAX], new_full[PATH_MAX];
        if (new_self ||
            read_fd_path(new_parent, new_dir_path, sizeof(new_dir_path)) < 0 ||
            !join_path(new_dir_path, new_leaf, new_full, sizeof(new_full)) ||
            is_protected_rename_ancestor(new_full)) {
            close(fd);
            close(new_parent);
            reply_notif(id, 0, -EACCES, 0);
            return;
        }
        int r = linkat(fd, "", new_parent, new_leaf, flags);
        int e = errno;
        close(fd);
        close(new_parent);
        reply_notif(id, 0, r == 0 ? 0 : -e, 0);
        return;
    }

    rc = resolve_safe_target(pid, id, olddirfd, old_raw, true, follow_old, true, &old_parent, old_leaf, sizeof(old_leaf), &old_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    rc = resolve_safe_target(pid, id, newdirfd, new_raw, true, false, false, &new_parent, new_leaf, sizeof(new_leaf), &new_self, NULL);
    if (rc < 0) {
        close(old_parent);
        reply_notif(id, 0, rc, 0);
        return;
    }
    char new_dir_path[PATH_MAX], new_full[PATH_MAX];
    if (new_self ||
        read_fd_path(new_parent, new_dir_path, sizeof(new_dir_path)) < 0 ||
        !join_path(new_dir_path, new_leaf, new_full, sizeof(new_full)) ||
        is_protected_rename_ancestor(new_full)) {
        close(old_parent);
        close(new_parent);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    int r = linkat(old_parent, old_leaf, new_parent, new_leaf, flags & ~AT_SYMLINK_FOLLOW);
    int e = errno;
    close(old_parent);
    close(new_parent);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_symlink(pid_t pid, uint64_t id, uint64_t target_addr, int newdirfd, uint64_t linkpath_addr) {
    char target[PATH_MAX], link_raw[PATH_MAX];
    int rc = read_tracee_path(pid, id, target_addr, target, sizeof(target));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    rc = read_tracee_path(pid, id, linkpath_addr, link_raw, sizeof(link_raw));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, newdirfd, link_raw, true, false, false, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    if (is_self) {
        close(parent_fd);
        reply_notif(id, 0, -EEXIST, 0);
        return;
    }
    char dir_path[PATH_MAX], full_path[PATH_MAX];
    if (read_fd_path(parent_fd, dir_path, sizeof(dir_path)) < 0 ||
        !join_path(dir_path, leaf, full_path, sizeof(full_path)) ||
        is_protected_rename_ancestor(full_path)) {
        close(parent_fd);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    int r = symlinkat(target, parent_fd, leaf);
    int e = errno;
    close(parent_fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_truncate(pid_t pid, uint64_t id, uint64_t path_addr, off_t length) {
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, AT_FDCWD, raw_path, true, true, true, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    int fd = openat(parent_fd, leaf, O_WRONLY | O_NOFOLLOW | O_CLOEXEC);
    int e = errno;
    close(parent_fd);
    if (fd < 0) { reply_notif(id, 0, -e, 0); return; }
    int r = ftruncate(fd, length);
    e = errno;
    close(fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_chmod(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, mode_t mode, int flags) {
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    bool follow = (flags & AT_SYMLINK_NOFOLLOW) == 0;
    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, dirfd, raw_path, true, follow, true, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    /* Pin the final component with O_PATH | O_NOFOLLOW so a symlink swap cannot escape between
     * resolve_safe_target and chmod, and so AT_SYMLINK_NOFOLLOW works consistently without
     * hitting glibc's fchmodat(..., AT_SYMLINK_NOFOLLOW) ENOTSUP stub. */
    int target_fd = (strcmp(leaf, ".") == 0)
        ? parent_fd
        : openat(parent_fd, leaf, O_PATH | O_NOFOLLOW | O_CLOEXEC);
    int open_e = errno;
    if (target_fd != parent_fd) {
        close(parent_fd);
    }
    if (target_fd < 0) {
        reply_notif(id, 0, -open_e, 0);
        return;
    }
    char target_path[PATH_MAX];
    if (read_fd_path(target_fd, target_path, sizeof(target_path)) < 0 || is_path_denied(target_path, true)) {
        close(target_fd);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    struct stat st;
    if (fstat(target_fd, &st) < 0) {
        int e = errno;
        close(target_fd);
        reply_notif(id, 0, -e, 0);
        return;
    }
    if (S_ISLNK(st.st_mode)) {
        close(target_fd);
        reply_notif(id, 0, follow ? -ELOOP : -EOPNOTSUPP, 0);
        return;
    }
    char proc_fd[64];
    snprintf(proc_fd, sizeof(proc_fd), "/proc/self/fd/%d", target_fd);
    int r = chmod(proc_fd, mode);
    int e = errno;
    close(target_fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_fchmod(pid_t pid, uint64_t id, int tracee_fd, mode_t mode) {
    int fd = open_tracee_base_fd(pid, id, tracee_fd, true);
    if (fd < 0) { reply_notif(id, 0, fd, 0); return; }
    char fd_path[PATH_MAX];
    if (read_fd_path(fd, fd_path, sizeof(fd_path)) < 0 || is_path_denied(fd_path, true)) {
        close(fd);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    char proc_fd[64];
    snprintf(proc_fd, sizeof(proc_fd), "/proc/self/fd/%d", fd);
    int r = chmod(proc_fd, mode);
    int e = errno;
    close(fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_fchown(pid_t pid, uint64_t id, int tracee_fd, uid_t owner, gid_t group) {
    int fd = open_tracee_base_fd(pid, id, tracee_fd, true);
    if (fd < 0) { reply_notif(id, 0, fd, 0); return; }
    char fd_path[PATH_MAX];
    if (read_fd_path(fd, fd_path, sizeof(fd_path)) < 0 || is_path_denied(fd_path, true)) {
        close(fd);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    int r = fchownat(fd, "", owner, group, AT_EMPTY_PATH);
    int e = errno;
    close(fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_chown(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, uid_t owner, gid_t group, int flags) {
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }

    if ((flags & AT_EMPTY_PATH) && raw_path[0] == '\0') {
        int fd = open_tracee_base_fd(pid, id, dirfd, true);
        if (fd < 0) { reply_notif(id, 0, fd, 0); return; }
        char fd_path[PATH_MAX];
        if (read_fd_path(fd, fd_path, sizeof(fd_path)) < 0 || is_path_denied(fd_path, true)) {
            close(fd);
            reply_notif(id, 0, -EACCES, 0);
            return;
        }
        int r = fchownat(fd, "", owner, group, flags);
        int e = errno;
        close(fd);
        reply_notif(id, 0, r == 0 ? 0 : -e, 0);
        return;
    }

    bool follow = (flags & AT_SYMLINK_NOFOLLOW) == 0;
    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, dirfd, raw_path, true, follow, true, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    int r = fchownat(parent_fd, leaf, owner, group, AT_SYMLINK_NOFOLLOW);
    int e = errno;
    close(parent_fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_utimensat_ts(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, const struct timespec *ts_ptr, int flags) {
    if (path_addr == 0) {
        /* Operating directly on `dirfd` itself. */
        int fd = open_tracee_base_fd(pid, id, dirfd, true);
        if (fd < 0) { reply_notif(id, 0, fd, 0); return; }
        char fd_path[PATH_MAX];
        if (read_fd_path(fd, fd_path, sizeof(fd_path)) < 0 || is_path_denied(fd_path, true)) {
            close(fd);
            reply_notif(id, 0, -EACCES, 0);
            return;
        }
        int r = (int)syscall(SYS_utimensat, fd, NULL, ts_ptr, flags);
        int e = errno;
        close(fd);
        reply_notif(id, 0, r == 0 ? 0 : -e, 0);
        return;
    }
    char raw_path[PATH_MAX];
    int rc = read_tracee_path(pid, id, path_addr, raw_path, sizeof(raw_path));
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    bool follow = (flags & AT_SYMLINK_NOFOLLOW) == 0;
    int parent_fd = -1;
    char leaf[NAME_MAX + 1];
    bool is_self = false;
    rc = resolve_safe_target(pid, id, dirfd, raw_path, true, follow, true, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
    if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
    int r = utimensat(parent_fd, leaf, ts_ptr, AT_SYMLINK_NOFOLLOW);
    int e = errno;
    close(parent_fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

static void handle_utimensat(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, uint64_t times_addr, int flags) {
    struct timespec ts[2];
    const struct timespec *ts_ptr = NULL;
    if (times_addr != 0) {
        int rc = read_tracee_mem(pid, id, times_addr, ts, sizeof(ts));
        if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
        ts_ptr = ts;
    }
    handle_utimensat_ts(pid, id, dirfd, path_addr, ts_ptr, flags);
}

#ifdef SYS_utime
static void handle_utime(pid_t pid, uint64_t id, uint64_t path_addr, uint64_t times_addr) {
    struct timespec ts[2];
    const struct timespec *ts_ptr = NULL;
    if (times_addr != 0) {
        struct utimbuf ub;
        int rc = read_tracee_mem(pid, id, times_addr, &ub, sizeof(ub));
        if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
        ts[0].tv_sec = ub.actime;
        ts[0].tv_nsec = 0;
        ts[1].tv_sec = ub.modtime;
        ts[1].tv_nsec = 0;
        ts_ptr = ts;
    }
    handle_utimensat_ts(pid, id, AT_FDCWD, path_addr, ts_ptr, 0);
}
#endif

#if defined(SYS_utimes) || defined(SYS_futimesat)
static void handle_utimes_common(pid_t pid, uint64_t id, int dirfd, uint64_t path_addr, uint64_t tv_addr) {
    struct timespec ts[2];
    const struct timespec *ts_ptr = NULL;
    if (tv_addr != 0) {
        struct timeval tv[2];
        int rc = read_tracee_mem(pid, id, tv_addr, tv, sizeof(tv));
        if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
        if (tv[0].tv_usec < 0 || tv[0].tv_usec >= 1000000 || tv[1].tv_usec < 0 || tv[1].tv_usec >= 1000000) {
            reply_notif(id, 0, -EINVAL, 0);
            return;
        }
        ts[0].tv_sec = tv[0].tv_sec;
        ts[0].tv_nsec = tv[0].tv_usec * 1000L;
        ts[1].tv_sec = tv[1].tv_sec;
        ts[1].tv_nsec = tv[1].tv_usec * 1000L;
        ts_ptr = ts;
    }
    handle_utimensat_ts(pid, id, dirfd, path_addr, ts_ptr, 0);
}
#endif

static void handle_xattr(pid_t pid, uint64_t id, int nr, const __u64 *args) {
    bool is_fd_op = (nr == SYS_fsetxattr || nr == SYS_fremovexattr);
    int target_fd = -1;
    bool follow = (nr == SYS_setxattr || nr == SYS_removexattr);
    if (is_fd_op) {
        target_fd = open_tracee_base_fd(pid, id, (int)args[0], true);
        if (target_fd < 0) { reply_notif(id, 0, target_fd, 0); return; }
    } else {
        char raw_path[PATH_MAX];
        int rc = read_tracee_path(pid, id, args[0], raw_path, sizeof(raw_path));
        if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
        int parent_fd = -1;
        char leaf[NAME_MAX + 1];
        bool is_self = false;
        rc = resolve_safe_target(pid, id, AT_FDCWD, raw_path, true, follow, true, &parent_fd, leaf, sizeof(leaf), &is_self, NULL);
        if (rc < 0) { reply_notif(id, 0, rc, 0); return; }
        target_fd = (strcmp(leaf, ".") == 0)
            ? parent_fd
            : openat(parent_fd, leaf, O_PATH | O_NOFOLLOW | O_CLOEXEC);
        int open_e = errno;
        if (target_fd != parent_fd) {
            close(parent_fd);
        }
        if (target_fd < 0) { reply_notif(id, 0, -open_e, 0); return; }
    }

    char target_path[PATH_MAX];
    if (read_fd_path(target_fd, target_path, sizeof(target_path)) < 0 || is_path_denied(target_path, true)) {
        close(target_fd);
        reply_notif(id, 0, -EACCES, 0);
        return;
    }
    struct stat st;
    if (fstat(target_fd, &st) < 0) {
        int e = errno;
        close(target_fd);
        reply_notif(id, 0, -e, 0);
        return;
    }
    if (S_ISLNK(st.st_mode)) {
        close(target_fd);
        reply_notif(id, 0, follow ? -ELOOP : -EPERM, 0);
        return;
    }

    char name[XATTR_NAME_MAX + 1];
    int rc = read_tracee_path(pid, id, args[1], name, sizeof(name));
    if (rc < 0) { close(target_fd); reply_notif(id, 0, rc, 0); return; }

    char proc_fd[64];
    snprintf(proc_fd, sizeof(proc_fd), "/proc/self/fd/%d", target_fd);
    if (nr == SYS_removexattr || nr == SYS_lremovexattr || nr == SYS_fremovexattr) {
        int r = removexattr(proc_fd, name);
        int e = errno;
        close(target_fd);
        reply_notif(id, 0, r == 0 ? 0 : -e, 0);
        return;
    }
    size_t sz = (size_t)args[3];
    if (sz > 65536) { close(target_fd); reply_notif(id, 0, -E2BIG, 0); return; }
    void *val = sz > 0 ? malloc(sz) : NULL;
    if (sz > 0 && !val) { close(target_fd); reply_notif(id, 0, -ENOMEM, 0); return; }
    if (sz > 0) {
        rc = read_tracee_mem(pid, id, args[2], val, sz);
        if (rc < 0) { free(val); close(target_fd); reply_notif(id, 0, rc, 0); return; }
    }
    int r = setxattr(proc_fd, name, val, sz, (int)args[4]);
    int e = errno;
    free(val);
    close(target_fd);
    reply_notif(id, 0, r == 0 ? 0 : -e, 0);
}

/* Normalize a tracee-supplied path component-by-component only enough to detect
 * `/proc/self`, `/proc/thread-self`, `/dev/fd`, and `/dev/std*` even with redundant
 * slashes (`//proc/self`) or `/./` segments, or relative references under `/proc` or `/dev`.
 * Returns:
 *   1 if rewritten into `out`
 *   0 if safe to pass through unchanged
 *  -1 if the path is a suspicious/unrewritable proc-self/dev-fd escape attempt (deny)
 */
static bool path_has_suspicious_self_component(const char *p) {
    const char *s = p;
    while (*s) {
        while (*s == '/') s++;
        if (*s == '\0') break;
        const char *end = s;
        while (*end && *end != '/') end++;
        size_t len = (size_t)(end - s);
        if ((len == 4 && memcmp(s, "self", 4) == 0) ||
            (len == 11 && memcmp(s, "thread-self", 11) == 0) ||
            (len == 2 && memcmp(s, "fd", 2) == 0) ||
            (len == 5 && memcmp(s, "stdin", 5) == 0) ||
            (len == 6 && (memcmp(s, "stdout", 6) == 0 || memcmp(s, "stderr", 6) == 0))) {
            return true;
        }
        s = end;
    }
    return false;
}

static bool strip_leading_slash_dot_prefix(const char *raw, const char **out_rest) {
    const char *p = raw;
    if (*p != '/') return false;
    while (*p == '/') p++;
    while (p[0] == '.' && (p[1] == '/' || p[1] == '\0')) {
        p++;
        while (*p == '/') p++;
    }
    *out_rest = p;
    return true;
}

static int rewrite_ro_openat2_path(
    pid_t pid,
    const char *raw_path,
    const char *base_path,
    char *out,
    size_t out_cap
) {
    const char *after_root = NULL;
    if (strip_leading_slash_dot_prefix(raw_path, &after_root)) {
        const char *seg1 = after_root;
        const char *seg1_end = seg1;
        while (*seg1_end && *seg1_end != '/') seg1_end++;
        size_t seg1_len = (size_t)(seg1_end - seg1);
        const char *rest1 = seg1_end;
        while (*rest1 == '/') rest1++;
        while (rest1[0] == '.' && (rest1[1] == '/' || rest1[1] == '\0')) {
            rest1++;
            while (*rest1 == '/') rest1++;
        }
        if (seg1_len == 4 && memcmp(seg1, "proc", 4) == 0) {
            if (strcmp(rest1, "self") == 0 || strncmp(rest1, "self/", 5) == 0) {
                int n = snprintf(out, out_cap, "/proc/%d%s", pid, rest1 + 4);
                return (n < 0 || (size_t)n >= out_cap) ? -ENAMETOOLONG : 1;
            }
            if (strcmp(rest1, "thread-self") == 0 || strncmp(rest1, "thread-self/", 12) == 0) {
                int n = snprintf(out, out_cap, "/proc/%d%s", pid, rest1 + 11);
                return (n < 0 || (size_t)n >= out_cap) ? -ENAMETOOLONG : 1;
            }
            if (path_has_suspicious_self_component(rest1)) {
                return -EACCES;
            }
        } else if (seg1_len == 3 && memcmp(seg1, "dev", 3) == 0) {
            if (strcmp(rest1, "fd") == 0 || strncmp(rest1, "fd/", 3) == 0) {
                int n = snprintf(out, out_cap, "/proc/%d/fd%s", pid, rest1 + 2);
                return (n < 0 || (size_t)n >= out_cap) ? -ENAMETOOLONG : 1;
            }
            if (strcmp(rest1, "stdin") == 0) {
                snprintf(out, out_cap, "/proc/%d/fd/0", pid);
                return 1;
            }
            if (strcmp(rest1, "stdout") == 0) {
                snprintf(out, out_cap, "/proc/%d/fd/1", pid);
                return 1;
            }
            if (strcmp(rest1, "stderr") == 0) {
                snprintf(out, out_cap, "/proc/%d/fd/2", pid);
                return 1;
            }
            if (path_has_suspicious_self_component(rest1)) {
                return -EACCES;
            }
        } else if (path_has_suspicious_self_component(after_root) &&
                   (strstr(after_root, "..") != NULL)) {
            /* Reject tricky traversal paths like `/tmp/../proc/self/fd/3`. */
            return -EACCES;
        }
        return 0;
    }

    /* Relative path: block `self`/`thread-self`/`fd`/`std*` under `/proc` or `/dev`, or any `..` traversal into them. */
    if (base_path &&
        (strcmp(base_path, "/proc") == 0 || strncmp(base_path, "/proc/", 6) == 0 ||
         strcmp(base_path, "/dev") == 0 || strncmp(base_path, "/dev/", 5) == 0 ||
         strstr(raw_path, "..") != NULL)) {
        if (path_has_suspicious_self_component(raw_path)) {
            return -EACCES;
        }
    }
    return 0;
}

static void dispatch_notif(const struct seccomp_notif *req) {
    pid_t pid = (pid_t)req->pid;
    uint64_t id = req->id;
    int nr = req->data.nr;
    const __u64 *a = req->data.args;

    switch (nr) {
        case SYS_openat:
            handle_open_common(pid, id, (int)a[0], a[1], a[2], a[3], 0);
            break;
#ifdef SYS_openat2
        case SYS_openat2: {
            struct open_how how;
            memset(&how, 0, sizeof(how));
            size_t sz = (size_t)a[3];
            if (sz < sizeof(how) || sz > 4096) {
                reply_notif(id, 0, -EINVAL, 0);
                break;
            }
            int rc = read_tracee_mem(pid, id, a[2], &how, sizeof(how));
            if (rc < 0) { reply_notif(id, 0, rc, 0); break; }
            if ((how.flags & WRITE_OPEN_MASK) == 0) {
                /* Read-only `openat2`: execute directly in supervisor with copied `how` so
                 * read-only `.git` reads work with zero TOCTOU on tracee's `open_how`.
                 * Preserve `RESOLVE_IN_ROOT` / `RESOLVE_BENEATH` `dirfd` confinement, rewrite
                 * normalized `/proc/self`, `/proc/thread-self`, and `/dev/fd|std*` paths to
                 * `/proc/<pid>/...`, and fail closed if `read_fd_path` fails or resolves into
                 * the supervisor's own `/proc/<supervisor_pid>` namespace. */
                char raw_path[PATH_MAX];
                rc = read_tracee_path(pid, id, a[1], raw_path, sizeof(raw_path));
                if (rc < 0) { reply_notif(id, 0, rc, 0); break; }

                bool confined_to_dirfd = (how.resolve & (RESOLVE_IN_ROOT | RESOLVE_BENEATH)) != 0;
                int base_fd = -1;
                if (raw_path[0] == '/' && !confined_to_dirfd) {
                    base_fd = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
                    if (base_fd < 0) { reply_notif(id, 0, -errno, 0); break; }
                } else {
                    base_fd = open_tracee_base_fd(pid, id, (int)a[0], false);
                    if (base_fd < 0) { reply_notif(id, 0, base_fd, 0); break; }
                }
                char base_path[PATH_MAX];
                if (read_fd_path(base_fd, base_path, sizeof(base_path)) < 0) {
                    close(base_fd);
                    reply_notif(id, 0, -EACCES, 0);
                    break;
                }
                char rewritten_path[PATH_MAX];
                const char *open_path = raw_path;
                if (!confined_to_dirfd) {
                    int rw = rewrite_ro_openat2_path(pid, raw_path, base_path, rewritten_path, sizeof(rewritten_path));
                    if (rw < 0) {
                        close(base_fd);
                        reply_notif(id, 0, rw, 0);
                        break;
                    }
                    if (rw > 0) {
                        open_path = rewritten_path;
                    }
                } else if (path_has_suspicious_self_component(raw_path)) {
                    close(base_fd);
                    reply_notif(id, 0, -EACCES, 0);
                    break;
                }
                struct open_how ro_how = how;
                ro_how.flags = (ro_how.flags & ~(uint64_t)O_CLOEXEC) | O_CLOEXEC;
                int opened_fd = (int)syscall(SYS_openat2, base_fd, open_path, &ro_how, sizeof(ro_how));
                int saved_e = errno;
                close(base_fd);
                if (opened_fd < 0) { reply_notif(id, 0, -saved_e, 0); break; }
                char ro_final[PATH_MAX];
                if (read_fd_path(opened_fd, ro_final, sizeof(ro_final)) < 0 ||
                    is_hidden_path(ro_final)) {
                    close(opened_fd);
                    reply_notif(id, 0, -EACCES, 0);
                    break;
                }
                char sup_prefix[64];
                int sp_len = snprintf(sup_prefix, sizeof(sup_prefix), "/proc/%d", (int)getpid());
                if (sp_len > 0 && strncmp(ro_final, sup_prefix, (size_t)sp_len) == 0 &&
                    (ro_final[sp_len] == '\0' || ro_final[sp_len] == '/')) {
                    close(opened_fd);
                    reply_notif(id, 0, -EACCES, 0);
                    break;
                }
                struct seccomp_notif_addfd addfd;
                memset(&addfd, 0, sizeof(addfd));
                addfd.id = id;
                addfd.flags = SECCOMP_ADDFD_FLAG_SEND;
                addfd.srcfd = (uint32_t)opened_fd;
                addfd.newfd_flags = (how.flags & O_CLOEXEC) ? O_CLOEXEC : 0;
                int inj = ioctl(g_notify_fd, SECCOMP_IOCTL_NOTIF_ADDFD, &addfd);
                int add_e = errno;
                close(opened_fd);
                if (inj < 0 && add_e != ENOENT) { reply_notif(id, 0, -add_e, 0); }
                break;
            }
            handle_open_common(pid, id, (int)a[0], a[1], how.flags, how.mode, how.resolve);
            break;
        }
#endif
        case SYS_mkdirat:
            handle_mkdir(pid, id, (int)a[0], a[1], a[2]);
            break;
        case SYS_mknodat:
            handle_mknod(pid, id, (int)a[0], a[1], a[2], a[3]);
            break;
        case SYS_unlinkat:
            handle_unlink(pid, id, (int)a[0], a[1], (int)a[2]);
            break;
        case SYS_renameat2:
            handle_rename(pid, id, (int)a[0], a[1], (int)a[2], a[3], (unsigned int)a[4]);
            break;
#ifdef SYS_renameat
        case SYS_renameat:
            handle_rename(pid, id, (int)a[0], a[1], (int)a[2], a[3], 0);
            break;
#endif
        case SYS_linkat:
            handle_link(pid, id, (int)a[0], a[1], (int)a[2], a[3], (int)a[4]);
            break;
        case SYS_symlinkat:
            handle_symlink(pid, id, a[0], (int)a[1], a[2]);
            break;
        case SYS_truncate:
            handle_truncate(pid, id, a[0], (off_t)a[1]);
            break;
        case SYS_fchmodat:
            handle_chmod(pid, id, (int)a[0], a[1], (mode_t)a[2], 0);
            break;
#ifdef SYS_fchmodat2
        case SYS_fchmodat2:
            handle_chmod(pid, id, (int)a[0], a[1], (mode_t)a[2], (int)a[3]);
            break;
#endif
        case SYS_fchmod:
            handle_fchmod(pid, id, (int)a[0], (mode_t)a[1]);
            break;
        case SYS_fchownat:
            handle_chown(pid, id, (int)a[0], a[1], (uid_t)a[2], (gid_t)a[3], (int)a[4]);
            break;
        case SYS_fchown:
            handle_fchown(pid, id, (int)a[0], (uid_t)a[1], (gid_t)a[2]);
            break;
        case SYS_utimensat:
            handle_utimensat(pid, id, (int)a[0], a[1], a[2], (int)a[3]);
            break;
#ifdef SYS_utime
        case SYS_utime:
            handle_utime(pid, id, a[0], a[1]);
            break;
#endif
#ifdef SYS_utimes
        case SYS_utimes:
            handle_utimes_common(pid, id, AT_FDCWD, a[0], a[1]);
            break;
#endif
#ifdef SYS_futimesat
        case SYS_futimesat:
            handle_utimes_common(pid, id, (int)a[0], a[1], a[2]);
            break;
#endif
        case SYS_setxattr:
        case SYS_lsetxattr:
        case SYS_fsetxattr:
        case SYS_removexattr:
        case SYS_lremovexattr:
        case SYS_fremovexattr:
            handle_xattr(pid, id, nr, a);
            break;
#ifdef SYS_open
        case SYS_open:
            handle_open_common(pid, id, AT_FDCWD, a[0], a[1], a[2], 0);
            break;
#endif
#ifdef SYS_creat
        case SYS_creat:
            handle_open_common(pid, id, AT_FDCWD, a[0], O_CREAT | O_WRONLY | O_TRUNC, a[1], 0);
            break;
#endif
#ifdef SYS_mkdir
        case SYS_mkdir:
            handle_mkdir(pid, id, AT_FDCWD, a[0], a[1]);
            break;
#endif
#ifdef SYS_mknod
        case SYS_mknod:
            handle_mknod(pid, id, AT_FDCWD, a[0], a[1], a[2]);
            break;
#endif
#ifdef SYS_unlink
        case SYS_unlink:
            handle_unlink(pid, id, AT_FDCWD, a[0], 0);
            break;
#endif
#ifdef SYS_rmdir
        case SYS_rmdir:
            handle_unlink(pid, id, AT_FDCWD, a[0], AT_REMOVEDIR);
            break;
#endif
#ifdef SYS_rename
        case SYS_rename:
            handle_rename(pid, id, AT_FDCWD, a[0], AT_FDCWD, a[1], 0);
            break;
#endif
#ifdef SYS_link
        case SYS_link:
            handle_link(pid, id, AT_FDCWD, a[0], AT_FDCWD, a[1], 0);
            break;
#endif
#ifdef SYS_symlink
        case SYS_symlink:
            handle_symlink(pid, id, a[0], AT_FDCWD, a[1]);
            break;
#endif
#ifdef SYS_chmod
        case SYS_chmod:
            handle_chmod(pid, id, AT_FDCWD, a[0], (mode_t)a[1], 0);
            break;
#endif
#ifdef SYS_chown
        case SYS_chown:
            handle_chown(pid, id, AT_FDCWD, a[0], (uid_t)a[1], (gid_t)a[2], 0);
            break;
#endif
#ifdef SYS_lchown
        case SYS_lchown:
            handle_chown(pid, id, AT_FDCWD, a[0], (uid_t)a[1], (gid_t)a[2], AT_SYMLINK_NOFOLLOW);
            break;
#endif
        default:
            reply_notif(id, 0, -EPERM, 0);
            break;
    }
}

/* --- Worker pool so blocking FIFO/device opens cannot deadlock other processes --- */

static struct seccomp_notif g_queue[QUEUE_CAP];
static size_t g_q_head = 0, g_q_tail = 0, g_q_count = 0;
static bool g_q_shutdown = false;
static pthread_mutex_t g_q_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_q_not_empty = PTHREAD_COND_INITIALIZER;
static pthread_cond_t g_q_not_full = PTHREAD_COND_INITIALIZER;

static void *worker_main(void *arg) {
    (void)arg;
    bool fs_ids_ok = set_worker_fs_ids();
    for (;;) {
        struct seccomp_notif req;
        pthread_mutex_lock(&g_q_mu);
        while (g_q_count == 0 && !g_q_shutdown) {
            pthread_cond_wait(&g_q_not_empty, &g_q_mu);
        }
        if (g_q_count == 0 && g_q_shutdown) {
            pthread_mutex_unlock(&g_q_mu);
            return NULL;
        }
        req = g_queue[g_q_head];
        g_q_head = (g_q_head + 1) % QUEUE_CAP;
        g_q_count--;
        pthread_cond_signal(&g_q_not_full);
        pthread_mutex_unlock(&g_q_mu);

        if (!fs_ids_ok) {
            reply_notif(req.id, 0, -EACCES, 0);
            continue;
        }
        dispatch_notif(&req);
    }
}

static void enqueue_notif(const struct seccomp_notif *req) {
    pthread_mutex_lock(&g_q_mu);
    while (g_q_count == QUEUE_CAP) {
        pthread_cond_wait(&g_q_not_full, &g_q_mu);
    }
    g_queue[g_q_tail] = *req;
    g_q_tail = (g_q_tail + 1) % QUEUE_CAP;
    g_q_count++;
    pthread_cond_signal(&g_q_not_empty);
    pthread_mutex_unlock(&g_q_mu);
}

/* --- BPF filter construction --- */

struct bpf_buf {
    struct sock_filter insns[512];
    size_t len;
};

static void bpf_emit(struct bpf_buf *b, uint16_t code, uint8_t jt, uint8_t jf, uint32_t k) {
    if (b->len >= 512) {
        fprintf(stderr, "superviser-git-guard: BPF buffer overflow\n");
        _exit(126);
    }
    b->insns[b->len++] = (struct sock_filter){ code, jt, jf, k };
}

static void bpf_notify_syscall(struct bpf_buf *b, uint32_t nr) {
    bpf_emit(b, BPF_JMP | BPF_JEQ | BPF_K, 0, 1, nr);
    bpf_emit(b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_USER_NOTIF);
}

static void bpf_deny_syscall(struct bpf_buf *b, uint32_t nr, uint32_t err) {
    bpf_emit(b, BPF_JMP | BPF_JEQ | BPF_K, 0, 1, nr);
    bpf_emit(b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ERRNO | (err & SECCOMP_RET_DATA));
}

/* Notify `nr` only when argument `arg_idx` (low 32 bits) has any bit in `WRITE_OPEN_MASK`. */
static void bpf_notify_if_write_open(struct bpf_buf *b, uint32_t nr, uint32_t arg_idx) {
    uint32_t arg_off = (uint32_t)(offsetof(struct seccomp_data, args) + arg_idx * sizeof(uint64_t));
    /* If nr != current syscall, skip 5 instructions (to next rule). */
    bpf_emit(b, BPF_JMP | BPF_JEQ | BPF_K, 0, 5, nr);
    bpf_emit(b, BPF_LD | BPF_W | BPF_ABS, 0, 0, arg_off);
    bpf_emit(b, BPF_JMP | BPF_JSET | BPF_K, 0, 1, (uint32_t)WRITE_OPEN_MASK);
    bpf_emit(b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_USER_NOTIF);
    bpf_emit(b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ALLOW);
    /* Reload nr for subsequent checks (unreachable here, kept safe). */
    bpf_emit(b, BPF_LD | BPF_W | BPF_ABS, 0, 0, (uint32_t)offsetof(struct seccomp_data, nr));
}

/* Deny `nr` with `err` when argument `arg_idx` (low 32 bits) has any bit in `mask`. */
static void bpf_deny_if_arg_mask(struct bpf_buf *b, uint32_t nr, uint32_t arg_idx, uint32_t mask, uint32_t err) {
    uint32_t arg_off = (uint32_t)(offsetof(struct seccomp_data, args) + arg_idx * sizeof(uint64_t));
    bpf_emit(b, BPF_JMP | BPF_JEQ | BPF_K, 0, 5, nr);
    bpf_emit(b, BPF_LD | BPF_W | BPF_ABS, 0, 0, arg_off);
    bpf_emit(b, BPF_JMP | BPF_JSET | BPF_K, 0, 1, mask);
    bpf_emit(b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ERRNO | (err & SECCOMP_RET_DATA));
    bpf_emit(b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ALLOW);
    bpf_emit(b, BPF_LD | BPF_W | BPF_ABS, 0, 0, (uint32_t)offsetof(struct seccomp_data, nr));
}

static int install_seccomp_filter(void) {
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) {
        perror("superviser-git-guard: prctl(PR_SET_NO_NEW_PRIVS)");
        return -1;
    }

    struct bpf_buf b = { .len = 0 };
    /* Verify architecture strictly (blocks x32/compat syscall tables). */
    bpf_emit(&b, BPF_LD | BPF_W | BPF_ABS, 0, 0, (uint32_t)offsetof(struct seccomp_data, arch));
    bpf_emit(&b, BPF_JMP | BPF_JEQ | BPF_K, 1, 0, GUARD_AUDIT_ARCH);
    bpf_emit(&b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_KILL_PROCESS);

    /* Load syscall number. */
    bpf_emit(&b, BPF_LD | BPF_W | BPF_ABS, 0, 0, (uint32_t)offsetof(struct seccomp_data, nr));

    /* Block io_uring, file-handle opens, and namespace/mount manipulation so tracees cannot
     * bind-mount `/workspace` outside `g_protect_roots` to evade path prefix checks. */
#ifdef SYS_io_uring_setup
    bpf_deny_syscall(&b, SYS_io_uring_setup, EPERM);
#endif
#ifdef SYS_open_by_handle_at
    bpf_deny_syscall(&b, SYS_open_by_handle_at, EPERM);
#endif
#ifdef SYS_unshare
    bpf_deny_syscall(&b, SYS_unshare, EPERM);
#endif
#ifdef SYS_setns
    bpf_deny_syscall(&b, SYS_setns, EPERM);
#endif
#ifdef SYS_mount
    bpf_deny_syscall(&b, SYS_mount, EPERM);
#endif
#ifdef SYS_umount2
    bpf_deny_syscall(&b, SYS_umount2, EPERM);
#endif
#ifdef SYS_pivot_root
    bpf_deny_syscall(&b, SYS_pivot_root, EPERM);
#endif
#ifdef SYS_open_tree
    bpf_deny_syscall(&b, SYS_open_tree, EPERM);
#endif
#ifdef SYS_move_mount
    bpf_deny_syscall(&b, SYS_move_mount, EPERM);
#endif
#ifdef SYS_fsmount
    bpf_deny_syscall(&b, SYS_fsmount, EPERM);
#endif
#ifdef SYS_fsopen
    bpf_deny_syscall(&b, SYS_fsopen, EPERM);
#endif
#ifdef SYS_fsconfig
    bpf_deny_syscall(&b, SYS_fsconfig, EPERM);
#endif
#ifdef SYS_mount_setattr
    bpf_deny_syscall(&b, SYS_mount_setattr, EPERM);
#endif
#ifdef SYS_clone3
    /* Returning ENOSYS causes glibc/musl/runtimes to fall back to `clone`, where BPF inspects
     * `flags` directly and rejects CLONE_NEWUSER / CLONE_NEWNS. */
    bpf_deny_syscall(&b, SYS_clone3, ENOSYS);
#endif
    bpf_deny_if_arg_mask(&b, SYS_clone, 0, (uint32_t)(CLONE_NEWUSER | CLONE_NEWNS), EPERM);

    if (g_hidden_rule_count > 0) {
        /* Trap both read and write opens when hidden_paths are configured. */
        bpf_notify_syscall(&b, SYS_openat);
#ifdef SYS_open
        bpf_notify_syscall(&b, SYS_open);
#endif
    } else {
        /* Fast-path openat/open: only trap to userspace on write/create/trunc/append/tmpfile. */
        bpf_notify_if_write_open(&b, SYS_openat, 2);
#ifdef SYS_open
        bpf_notify_if_write_open(&b, SYS_open, 1);
#endif
    }
#ifdef SYS_openat2
    bpf_notify_syscall(&b, SYS_openat2);
#endif
#ifdef SYS_creat
    bpf_notify_syscall(&b, SYS_creat);
#endif

    /* Path-mutating syscalls. */
    bpf_notify_syscall(&b, SYS_mkdirat);
    bpf_notify_syscall(&b, SYS_mknodat);
    bpf_notify_syscall(&b, SYS_unlinkat);
    bpf_notify_syscall(&b, SYS_renameat2);
#ifdef SYS_renameat
    bpf_notify_syscall(&b, SYS_renameat);
#endif
    bpf_notify_syscall(&b, SYS_linkat);
    bpf_notify_syscall(&b, SYS_symlinkat);
    bpf_notify_syscall(&b, SYS_truncate);
    bpf_notify_syscall(&b, SYS_fchmodat);
#ifdef SYS_fchmodat2
    bpf_notify_syscall(&b, SYS_fchmodat2);
#endif
    bpf_notify_syscall(&b, SYS_fchmod);
    bpf_notify_syscall(&b, SYS_fchownat);
    bpf_notify_syscall(&b, SYS_fchown);
    bpf_notify_syscall(&b, SYS_utimensat);
#ifdef SYS_utime
    bpf_notify_syscall(&b, SYS_utime);
#endif
#ifdef SYS_utimes
    bpf_notify_syscall(&b, SYS_utimes);
#endif
#ifdef SYS_futimesat
    bpf_notify_syscall(&b, SYS_futimesat);
#endif
    bpf_notify_syscall(&b, SYS_setxattr);
    bpf_notify_syscall(&b, SYS_lsetxattr);
    bpf_notify_syscall(&b, SYS_fsetxattr);
    bpf_notify_syscall(&b, SYS_removexattr);
    bpf_notify_syscall(&b, SYS_lremovexattr);
    bpf_notify_syscall(&b, SYS_fremovexattr);

#ifdef SYS_mkdir
    bpf_notify_syscall(&b, SYS_mkdir);
#endif
#ifdef SYS_mknod
    bpf_notify_syscall(&b, SYS_mknod);
#endif
#ifdef SYS_unlink
    bpf_notify_syscall(&b, SYS_unlink);
#endif
#ifdef SYS_rmdir
    bpf_notify_syscall(&b, SYS_rmdir);
#endif
#ifdef SYS_rename
    bpf_notify_syscall(&b, SYS_rename);
#endif
#ifdef SYS_link
    bpf_notify_syscall(&b, SYS_link);
#endif
#ifdef SYS_symlink
    bpf_notify_syscall(&b, SYS_symlink);
#endif
#ifdef SYS_chmod
    bpf_notify_syscall(&b, SYS_chmod);
#endif
#ifdef SYS_chown
    bpf_notify_syscall(&b, SYS_chown);
#endif
#ifdef SYS_lchown
    bpf_notify_syscall(&b, SYS_lchown);
#endif

    bpf_emit(&b, BPF_RET | BPF_K, 0, 0, SECCOMP_RET_ALLOW);

    struct sock_fprog prog = {
        .len = (unsigned short)b.len,
        .filter = b.insns,
    };
    int fd = (int)syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_NEW_LISTENER, &prog);
    if (fd < 0) {
        perror("superviser-git-guard: seccomp(SECCOMP_FILTER_FLAG_NEW_LISTENER)");
        return -1;
    }
    return fd;
}

static int send_fd(int sock, int fd) {
    char dummy = 'G';
    struct iovec iov = { .iov_base = &dummy, .iov_len = 1 };
    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } u;
    memset(&u, 0, sizeof(u));
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = u.buf;
    msg.msg_controllen = sizeof(u.buf);
    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cmsg), &fd, sizeof(int));
    return sendmsg(sock, &msg, 0) == 1 ? 0 : -1;
}

static int recv_fd(int sock) {
    char dummy = 0;
    struct iovec iov = { .iov_base = &dummy, .iov_len = 1 };
    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } u;
    memset(&u, 0, sizeof(u));
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = u.buf;
    msg.msg_controllen = sizeof(u.buf);
    if (recvmsg(sock, &msg, 0) <= 0) {
        return -1;
    }
    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
    if (!cmsg || cmsg->cmsg_level != SOL_SOCKET || cmsg->cmsg_type != SCM_RIGHTS) {
        return -1;
    }
    int fd = -1;
    memcpy(&fd, CMSG_DATA(cmsg), sizeof(int));
    return fd;
}

static void forward_signal(int sig) {
    pid_t pid = (pid_t)g_child_pid;
    if (pid > 0) {
        (void)kill(pid, sig);
    }
}

static void add_protect_root(const char *raw) {
    if (!raw || raw[0] != '/' || g_protect_root_count >= MAX_PROTECT_ROOTS) {
        return;
    }
    char resolved[PATH_MAX];
    const char *src = raw;
    if (realpath(raw, resolved) != NULL) {
        src = resolved;
    }
    size_t len = strlen(src);
    while (len > 1 && src[len - 1] == '/') {
        len--;
    }
    char *copy = malloc(len + 1);
    if (!copy) {
        perror("malloc");
        _exit(126);
    }
    memcpy(copy, src, len);
    copy[len] = '\0';
    g_protect_roots[g_protect_root_count] = copy;
    g_protect_root_lens[g_protect_root_count] = len;
    g_protect_root_count++;
}

static int run_self_test(void) {
    /* Verify component matcher across ASCII case variants, APFS default-ignorable code points,
     * and non-.git names. */
    const char *must_match[] = {
        ".git", ".GIT", ".Git", ".gIt", ".giT", ".GIt", ".GiT", ".gIT",
        ".\xE2\x80\x8Dgit",        /* U+200D ZWJ */
        ".git\xEF\xBB\xBF",        /* U+FEFF BOM */
        ".\xC2\xADGiT",            /* U+00AD soft hyphen */
        "\xE2\x80\x8B.g\xE2\x80\x8C""i\xE2\x81\xA0t", /* ZWSP + ZWNJ + WJ */
    };
    for (size_t i = 0; i < sizeof(must_match) / sizeof(must_match[0]); i++) {
        if (!is_git_component_n(must_match[i], strlen(must_match[i]))) {
            fprintf(stderr, "self-test failed: expected match for index %zu\n", i);
            return 1;
        }
    }
    const char *must_not_match[] = {
        "", ".", "..", "git", ".gitignore", ".github", ".gitmodules", ".gitattributes", ".git2", "a.git"
    };
    for (size_t i = 0; i < sizeof(must_not_match) / sizeof(must_not_match[0]); i++) {
        if (is_git_component_n(must_not_match[i], strlen(must_not_match[i]))) {
            fprintf(stderr, "self-test failed: unexpected match for %s\n", must_not_match[i]);
            return 1;
        }
    }
    g_protect_root_count = 0;
    add_protect_root("/workspace");
    add_protect_root("/folders");
    if (!is_protected_git_path("/workspace/.git") ||
        !is_protected_git_path("/workspace/.GIT/config") ||
        !is_protected_git_path("/workspace/.\xE2\x80\x8Dgit/hooks/pre-commit") ||
        !is_protected_git_path("/workspace/sub/pkg/.Git/config") ||
        !is_protected_git_path("/folders/extra/.GIT/commondir") ||
        is_protected_git_path("/workspace/.gitignore") ||
        is_protected_git_path("/workspace/src/main.rs") ||
        is_protected_git_path("/tmp/scratch/.git/config") ||
        is_protected_git_path("/home/agent/.cargo/git/db")) {
        fprintf(stderr, "self-test failed: path protection check mismatch\n");
        return 1;
    }

    /* Verify built-in protected repo and harness config write denies (including APFS case/ignorable). */
    const char *must_deny_write[] = {
        "/workspace/.gitmodules",
        "/workspace/.GITATTRIBUTES",
        "/workspace/.\xE2\x80\x8Dgitmodules",
        "/workspace/.claude/settings.json",
        "/workspace/.Claude/Settings.Local.JSON",
        "/workspace/.mcp.json",
        "/workspace/opencode.json",
        "/workspace/OpenCode.JSONC",
        "/workspace/.codex/config.toml",
        "/workspace/.entropy/config.toml",
        "/folders/extra/.claude/settings.json",
        "/folders/extra/.gitmodules",
    };
    for (size_t i = 0; i < sizeof(must_deny_write) / sizeof(must_deny_write[0]); i++) {
        if (!is_path_denied(must_deny_write[i], true) || is_path_denied(must_deny_write[i], false)) {
            fprintf(stderr, "self-test failed: protected config write/read mismatch for %s\n", must_deny_write[i]);
            return 1;
        }
    }
    if (!is_protected_rename_ancestor("/workspace/.claude") ||
        !is_protected_rename_ancestor("/workspace/.CODEX") ||
        !is_protected_rename_ancestor("/workspace/.entropy") ||
        is_protected_rename_ancestor("/workspace/src")) {
        fprintf(stderr, "self-test failed: rename ancestor check mismatch\n");
        return 1;
    }

    /* Verify hidden_paths and write_protected_paths CSV parsing + glob enforcement. */
    g_hidden_rule_count = 0;
    g_write_protected_rule_count = 0;
    load_rules_from_csv(g_hidden_rules, &g_hidden_rule_count, ".env,.env.*,secrets/,foo%2Cbar.key");
    load_rules_from_csv(g_write_protected_rules, &g_write_protected_rule_count, "tests/,.github/workflows/,CODEOWNERS");
    if (!is_path_denied("/workspace/.env", false) ||
        !is_path_denied("/workspace/.env", true) ||
        !is_path_denied("/workspace/api/.ENV.local", false) ||
        !is_path_denied("/workspace/secrets/token.txt", false) ||
        !is_path_denied("/workspace/foo,bar.key", false) ||
        is_path_denied("/workspace/.envrc", false) ||
        is_path_denied("/workspace/src/main.rs", false) ||
        !is_path_denied("/workspace/tests/auth.rs", true) ||
        is_path_denied("/workspace/tests/auth.rs", false) ||
        !is_path_denied("/workspace/crates/a/tests/x.rs", true) ||
        !is_path_denied("/workspace/.github/workflows/ci.yml", true) ||
        is_path_denied("/workspace/sub/.github/workflows/ci.yml", true) ||
        !is_path_denied("/workspace/sub/CODEOWNERS", true) ||
        !is_protected_rename_ancestor("/workspace/.github")) {
        fprintf(stderr, "self-test failed: hidden/write-protected rule mismatch\n");
        return 1;
    }
    return 0;
}

static void handle_sigchld(int sig) {
    (void)sig;
    g_sigchld = 1;
}

static void reap_zombies(pid_t main_child, bool *child_exited, int *child_status) {
    for (;;) {
        int st = 0;
        pid_t reaped = waitpid(-1, &st, WNOHANG);
        if (reaped <= 0) {
            break;
        }
        if (reaped == main_child && child_exited && child_status) {
            *child_exited = true;
            *child_status = st;
        }
    }
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--self-test") == 0) {
        return run_self_test();
    }
    int cmd_idx = 1;
    while (cmd_idx < argc) {
        if (strcmp(argv[cmd_idx], "--") == 0) {
            cmd_idx++;
            break;
        } else if (strcmp(argv[cmd_idx], "--uid") == 0 && cmd_idx + 1 < argc) {
            g_target_uid = (uid_t)strtoul(argv[cmd_idx + 1], NULL, 10);
            g_have_target_id = true;
            cmd_idx += 2;
        } else if (strcmp(argv[cmd_idx], "--gid") == 0 && cmd_idx + 1 < argc) {
            g_target_gid = (gid_t)strtoul(argv[cmd_idx + 1], NULL, 10);
            g_have_target_id = true;
            cmd_idx += 2;
        } else if (strcmp(argv[cmd_idx], "--protect-root") == 0 && cmd_idx + 1 < argc) {
            add_protect_root(argv[cmd_idx + 1]);
            cmd_idx += 2;
        } else {
            break;
        }
    }

    if (cmd_idx >= argc) {
        fprintf(stderr, "Usage: superviser-git-guard [--uid U --gid G] [--protect-root PATH]... -- CMD [ARGS...]\n");
        return 2;
    }
    if (g_protect_root_count == 0) {
        add_protect_root("/workspace");
        add_protect_root("/folders");
    }
    load_rules_from_csv(g_hidden_rules, &g_hidden_rule_count, getenv("SUPERVISER_HIDDEN_PATHS"));
    load_rules_from_csv(
        g_write_protected_rules,
        &g_write_protected_rule_count,
        getenv("SUPERVISER_WRITE_PROTECTED_PATHS")
    );

    int sv[2];
    if (socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, sv) != 0) {
        perror("superviser-git-guard: socketpair");
        return 126;
    }

    pid_t pid = fork();
    if (pid < 0) {
        perror("superviser-git-guard: fork");
        return 126;
    }

    if (pid == 0) {
        close(sv[0]);
        /* Drop to target unprivileged UID/GID when started as root. */
        if (g_have_target_id && geteuid() == 0) {
            if (setgroups(0, NULL) != 0 || setgid(g_target_gid) != 0 || setuid(g_target_uid) != 0) {
                perror("superviser-git-guard: dropping privileges");
                _exit(126);
            }
        }
        int listener_fd = install_seccomp_filter();
        if (listener_fd < 0) {
            _exit(126);
        }
        if (send_fd(sv[1], listener_fd) != 0) {
            perror("superviser-git-guard: send_fd");
            _exit(126);
        }
        close(listener_fd);
        /* Wait for parent acknowledgement that workers are ready before exec. */
        char ack = 0;
        if (read(sv[1], &ack, 1) != 1 || ack != 'R') {
            _exit(126);
        }
        close(sv[1]);
        unsetenv("SUPERVISER_HIDDEN_PATHS");
        unsetenv("SUPERVISER_WRITE_PROTECTED_PATHS");
        execvp(argv[cmd_idx], &argv[cmd_idx]);
        perror("superviser-git-guard: execvp");
        _exit(errno == ENOENT ? 127 : 126);
    }

    close(sv[1]);
    g_child_pid = pid;

    /* Clear supervisor umask so tracee-read umask isn't applied a second time on openat/mkdirat/mknodat,
     * and drop root supplementary groups before spawning workers that use setfsuid/setfsgid. */
    umask(0);
    if (g_have_target_id && geteuid() == 0) {
        if (setgroups(0, NULL) != 0) {
            perror("superviser-git-guard: supervisor setgroups");
            kill(pid, SIGKILL);
            return 126;
        }
    }

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = forward_signal;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);

    struct sigaction sa_chld;
    memset(&sa_chld, 0, sizeof(sa_chld));
    sa_chld.sa_handler = handle_sigchld;
    sigaction(SIGCHLD, &sa_chld, NULL);

    g_notify_fd = recv_fd(sv[0]);
    if (g_notify_fd < 0) {
        fprintf(stderr, "superviser-git-guard: failed to receive seccomp listener fd\n");
        close(sv[0]);
        int st = 0;
        (void)waitpid(pid, &st, 0);
        return 126;
    }

    /* Prevent unprivileged child from inspecting/ptracing supervisor even if same UID. */
    (void)prctl(PR_SET_DUMPABLE, 0, 0, 0, 0);

    pthread_t workers[WORKER_COUNT];
    for (int i = 0; i < WORKER_COUNT; i++) {
        if (pthread_create(&workers[i], NULL, worker_main, NULL) != 0) {
            perror("superviser-git-guard: pthread_create");
            kill(pid, SIGKILL);
            return 126;
        }
    }

    /* Signal child to proceed with execvp. */
    char ready = 'R';
    if (write(sv[0], &ready, 1) != 1) {
        kill(pid, SIGKILL);
    }
    close(sv[0]);

    /* Notification receive loop until all traced processes exit (POLLHUP with no POLLIN).
     * Also reap reparented orphan processes since superviser-git-guard runs as PID 1 in VMs. */
    bool child_exited = false;
    int status = 0;
    struct seccomp_notif req;
    for (;;) {
        if (g_sigchld) {
            g_sigchld = 0;
            reap_zombies(pid, &child_exited, &status);
        }
        struct pollfd pfd = { .fd = g_notify_fd, .events = POLLIN };
        int prc = poll(&pfd, 1, -1);
        if (prc < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (pfd.revents & POLLIN) {
            memset(&req, 0, sizeof(req));
            if (ioctl(g_notify_fd, SECCOMP_IOCTL_NOTIF_RECV, &req) == 0) {
                enqueue_notif(&req);
            } else if (errno != EINTR && errno != ENOENT) {
                break;
            }
            continue;
        }
        if (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) {
            break;
        }
    }

    pthread_mutex_lock(&g_q_mu);
    g_q_shutdown = true;
    pthread_cond_broadcast(&g_q_not_empty);
    pthread_mutex_unlock(&g_q_mu);
    for (int i = 0; i < WORKER_COUNT; i++) {
        pthread_join(workers[i], NULL);
    }
    close(g_notify_fd);

    reap_zombies(pid, &child_exited, &status);
    if (!child_exited) {
        while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 1;
}
