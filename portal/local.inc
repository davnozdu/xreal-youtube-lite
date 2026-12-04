/* Included by the existing XREAL client to reuse its button handling and OSD. */
#define LOCAL_YT "/usrdata/opt/packages/youtube-local/xreal-yt"
/* SponsorBlock is on unless this marker exists: skipping sponsors is the default. */
#define LOCAL_SPONSOR_OFF "/usrdata/opt/packages/youtube-local/state/sponsorblock-off"

static void local_frame(const char *title, const char *footer) {
    osd_box(&display, 0, 0, display.width, display.height, 12, 14, 19);
    osd_box(&display, 0, 0, display.width, 120, 27, 31, 40);
    osd_text(&display, 64, 34, title, 4, 48);
    osd_text(&display, 64, display.height - 62, footer, 2, 100);
}

static int local_choose(const char *title, const char **labels, int count) {
    int selected = 0;
    for (;;) {
        local_frame(title, "+/- move    ALT select    2x ALT back");
        for (int i = 0; i < count; ++i) {
            int y = 154 + i * 95;
            if (i == selected) osd_box(&display, 54, y - 10, display.width - 108, 76, 46, 85, 114);
            osd_text(&display, 76, y + 8, labels[i], 3, 70);
        }
        osd_present(&display);
        int ev = next_event(60000);
        if (ev == EV_NEXT) selected = (selected + 1) % count;
        else if (ev == EV_PREV) selected = (selected + count - 1) % count;
        else if (ev == EV_OK) return selected;
        else if (ev == EV_BACK || ev == EV_IDLE || ev == EV_HOME) {
            go_home = 0;
            return -1;
        }
    }
}

static void local_login_code(char *line) {
    if (strncmp(line, "CODE\t", 5)) return;
    char *site = line + 5;
    char *code = strchr(site, '\t');
    if (!code) return;
    *code++ = 0;
    const char *previous = ui_login_site;
    ui_login_site = site;
    ui_draw_login(&display, code, NULL, "Enter this code in the browser on your phone or Mac.");
    osd_present(&display);
    ui_login_site = previous;
}

static int local_read(const char *command, const char *arg, char *out, size_t cap) {
    int fds[2];
    if (pipe(fds) != 0) return -1;
    pid_t pid = fork();
    if (pid == 0) {
        close(kfd);
        close(fds[0]);
        if (dup2(fds[1], STDOUT_FILENO) < 0) _exit(127);
        close(fds[1]);
        execl(LOCAL_YT, LOCAL_YT, command, arg, (char *)NULL);
        _exit(127);
    }
    close(fds[1]);
    if (pid < 0) { close(fds[0]); return -1; }
    (void)fcntl(fds[0], F_SETFL, O_NONBLOCK);
    size_t used = 0;
    int status = 0, cancelled = 0, code_shown = 0;
    for (;;) {
        char chunk[1024];
        ssize_t n;
        while ((n = read(fds[0], chunk, sizeof(chunk))) > 0) {
            size_t keep = (size_t)n;
            if (keep > cap - 1 - used) keep = cap - 1 - used;
            memcpy(out + used, chunk, keep);
            used += keep;
            out[used] = 0;
        }
        if (!code_shown && !strcmp(command, "login-portal") && strchr(out, '\n')) {
            *strchr(out, '\n') = 0;
            local_login_code(out);
            code_shown = 1;
        }
        pid_t finished = waitpid(pid, &status, WNOHANG);
        if (finished < 0) { cancelled = 1; break; }
        if (finished == pid) {
            /* The child can write and exit between the last read and waitpid. */
            while ((n = read(fds[0], chunk, sizeof(chunk))) > 0) {
                size_t keep = (size_t)n;
                if (keep > cap - 1 - used) keep = cap - 1 - used;
                memcpy(out + used, chunk, keep);
                used += keep;
            }
            break;
        }
        int ev = next_event(100);
        if (ev == EV_BACK || ev == EV_IDLE || ev == EV_HOME) {
            go_home = 0;
            kill(pid, SIGTERM);
            (void)waitpid(pid, &status, 0);
            cancelled = 1;
            break;
        }
    }
    close(fds[0]);
    out[used] = 0;
    if (cancelled) return 1;
    return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : -1;
}

static void local_play(const char *id) {
    char dir[] = "/tmp/xreal-yt-ui.XXXXXX";
    if (!mkdtemp(dir)) { message_screen("Cannot start video", "Temporary storage unavailable."); return; }
    char ready[128], go[128];
    snprintf(ready, sizeof ready, "%s/ready", dir);
    snprintf(go, sizeof go, "%s/go", dir);
    ui_draw_playing(&display, "Preparing video and original audio...");
    osd_present(&display);
    pid_t pid = fork();
    if (pid == 0) {
        if (setpgid(0, 0) != 0) _exit(127);
        close(kfd);
        if (setenv("XREAL_YT_HANDOFF", dir, 1) != 0) _exit(127);
        if (setenv("XREAL_YT_SPONSORBLOCK", access(LOCAL_SPONSOR_OFF, F_OK) == 0 ? "0" : "1", 1) != 0)
            _exit(127);
        execl(LOCAL_YT, LOCAL_YT, "play", id, (char *)NULL);
        _exit(127);
    }
    int status = -1, released = 0, cancelled = 0;
    if (pid > 0) {
        (void)setpgid(pid, pid);
        while (waitpid(pid, &status, WNOHANG) == 0) {
            if (access(ready, F_OK) == 0) {
                screen_close();
                pilot_continue();
                released = 1;
                int fd = open(go, O_WRONLY | O_CREAT, 0600);
                if (fd >= 0) close(fd);
                else kill(-pid, SIGTERM);
                (void)waitpid(pid, &status, 0);
                break;
            }
            int ev = next_event(100);
            if (ev == EV_BACK || ev == EV_IDLE || ev == EV_HOME) {
                go_home = 0;
                kill(-pid, SIGTERM);
                (void)waitpid(pid, &status, 0);
                cancelled = 1;
                break;
            }
        }
    }
    unlink(ready);
    unlink(go);
    rmdir(dir);
    if (released) {
        if (screen_open() != 0) { quit_all = 1; return; }
        pilot_pause();
    }
    if (!cancelled && (status == -1 || !WIFEXITED(status) || WEXITSTATUS(status) != 0))
        message_screen("Video unavailable", "Check the connection and the available H.264 / original AAC formats.");
}

static int local_description(const char *id) {
    char text[8192] = "";
    ui_draw_message(&display, "Loading description...", "");
    osd_present(&display);
    int status = local_read("describe", id, text, sizeof text);
    if (status != 0) {
        if (status < 0) message_screen("Description unavailable", "Check the connection.");
        return 0;
    }
    const char *page = text;
    for (;;) {
        local_frame("Description", "+ next page    - first page    ALT play    2x ALT back");
        const char *next = page;
        for (int i = 0; i < 16 && *next; ++i) {
            char line[97];
            size_t n = strcspn(next, "\n");
            if (n > sizeof(line) - 1) n = sizeof(line) - 1;
            while (n && ((unsigned char)next[n] & 0xC0) == 0x80) --n;
            memcpy(line, next, n);
            line[n] = 0;
            osd_text(&display, 64, 154 + i * 49, line, 2, 96);
            next += n;
            if (*next == '\n') ++next;
        }
        osd_present(&display);
        int ev = next_event(60000);
        if (ev == EV_NEXT && *next) page = next;
        else if (ev == EV_PREV) page = text;
        else if (ev == EV_OK) return 1;
        else if (ev == EV_BACK || ev == EV_IDLE || ev == EV_HOME) { go_home = 0; return 0; }
    }
}

static void local_search(void) {
    char query[160] = "", result[4096] = "";
    if (!kbd_run(&display, kfd, query, sizeof query) || !*query) return;
    ui_draw_message(&display, "Searching YouTube...", "");
    osd_present(&display);
    int status = local_read("search", query, result, sizeof result);
    if (status != 0) {
        if (status < 0) message_screen("Search unavailable", "Sign in on YouTube Local and check the connection.");
        return;
    }
    const char *labels[8], *ids[8];
    int count = 0;
    char *save = NULL;
    for (char *line = strtok_r(result, "\n", &save); line && count < 8; line = strtok_r(NULL, "\n", &save)) {
        char *title = strchr(line, '\t');
        if (!title) continue;
        *title++ = 0;
        ids[count] = line;
        labels[count++] = title;
    }
    if (!count) { message_screen("No videos", "Try another search."); return; }
    int selected = local_choose("Search results", labels, count);
    if (selected >= 0 && local_description(ids[selected])) local_play(ids[selected]);
}

static void local_history(void) {
    char text[6144] = "";
    ui_draw_message(&display, "Loading history...", "");
    osd_present(&display);
    int status = local_read("history", NULL, text, sizeof text);
    if (status != 0) {
        if (status < 0) message_screen("History unavailable", "Check the connection.");
        return;
    }
    if (!*text) { message_screen("No history yet", "Videos you watch here will appear in this list."); return; }
    const char *labels[10], *ids[10];
    int count = 0;
    char *save = NULL;
    for (char *line = strtok_r(text, "\n", &save); line && count < 10; line = strtok_r(NULL, "\n", &save)) {
        char *title = strchr(line, '\t');
        if (!title) continue;
        *title++ = 0;
        ids[count] = line;
        labels[count++] = title;
    }
    if (!count) { message_screen("No history yet", "Videos you watch here will appear in this list."); return; }
    int selected = local_choose("History", labels, count);
    if (selected >= 0) local_play(ids[selected]);
}

static void local_import_cookies(void) {
    char reply[512] = "";
    ui_draw_message(&display, "Importing cookies...", "");
    osd_present(&display);
    int status = local_read("import-cookies", "/media_data/cookies.txt", reply, sizeof reply);
    if (status == 0) message_screen("Cookies imported", "Account features are available now.");
    else if (status < 0) message_screen("No cookies.txt", "Copy cookies.txt to the glasses storage (top folder).");
}

static void local_account_history(void) {
    char text[6144] = "";
    ui_draw_message(&display, "Loading account history...", "");
    osd_present(&display);
    int status = local_read("account-history", NULL, text, sizeof text);
    if (status != 0) {
        if (status < 0) message_screen("Sign in required", "Use \"Sign in with a browser code\" once: the session then renews itself.");
        return;
    }
    if (!*text) { message_screen("Nothing in the account history", "Videos watched on other devices appear here."); return; }
    const char *labels[8], *ids[8];
    int count = 0;
    char *save = NULL;
    for (char *line = strtok_r(text, "\n", &save); line && count < 8; line = strtok_r(NULL, "\n", &save)) {
        char *title = strchr(line, '\t');
        if (!title) continue;
        *title++ = 0;
        ids[count] = line;
        labels[count++] = title;
    }
    if (!count) { message_screen("Nothing in the account history", "Videos watched on other devices appear here."); return; }
    int selected = local_choose("Account history", labels, count);
    if (selected >= 0) local_play(ids[selected]);
}

static void local_browser(void) {
    for (;;) {
        const char *labels[] = {"Play by URL or video ID", "Search YouTube", "History on the glasses",
            "Account history (other devices)", "Sign in with a browser code",
            access(LOCAL_SPONSOR_OFF, F_OK) == 0 ? "SponsorBlock: off" : "SponsorBlock: on",
            "Refresh cookies from cookies.txt"};
        int selected = local_choose("YouTube Local", labels, 7);
        if (selected < 0) return;
        if (selected == 0) {
            char id[200] = "";
            if (kbd_run(&display, kfd, id, sizeof id) && *id) local_play(id);
        } else if (selected == 1) {
            local_search();
        } else if (selected == 2) {
            local_history();
        } else if (selected == 3) {
            local_account_history();
        } else if (selected == 4) {
            char reply[512] = "";
            ui_draw_message(&display, "Connecting to YouTube...", "");
            osd_present(&display);
            int status = local_read("login-portal", NULL, reply, sizeof reply);
            if (status == 0) message_screen("Signed in", "This session is saved on the glasses.");
            else if (status < 0) message_screen("Sign-in unavailable", "Check the connection and local OAuth client configuration.");
        } else if (selected == 5) {
            if (access(LOCAL_SPONSOR_OFF, F_OK) == 0) {
                if (unlink(LOCAL_SPONSOR_OFF) != 0) message_screen("Could not save setting", "");
            } else {
                int fd = open(LOCAL_SPONSOR_OFF, O_WRONLY | O_CREAT, 0600);
                if (fd >= 0) close(fd);
                else message_screen("Could not save setting", "");
            }
        } else {
            local_import_cookies();
        }
    }
}
