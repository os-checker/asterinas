// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#include "../../common/test.h"

#define CONTROL "/proc/dynamic_debug/control"

static unsigned site_id;
static char site_module[512];

// Save the first parseable site's ID and module for later tests.
static int find_debug_site(void)
{
	FILE *file = fopen(CONTROL, "r");
	if (!file)
		return -1;

	char *line = NULL;
	size_t capacity = 0;
	char path[512], state[9];
	int found = 0;
	while (getline(&line, &capacity, file) != -1) {
		if (sscanf(line, "%u %511s %511s %8s", &site_id, path,
			   site_module, state) == 4) {
			found = 1;
			break;
		}
	}
	free(line);
	if (fclose(file) != 0)
		return -1;
	if (!found) {
		errno = ENOENT;
		return -1;
	}
	return 0;
}

static int expect_state(unsigned id, const char *expected)
{
	FILE *file = fopen(CONTROL, "r");
	if (!file)
		return -1;
	char *line = NULL;
	size_t capacity = 0;
	unsigned found;
	char state[9];
	int matched = 0;
	while (getline(&line, &capacity, file) != -1) {
		if (sscanf(line, "%u %*s %*s %8s", &found, state) == 2 &&
		    found == id) {
			matched = strcmp(state, expected) == 0;
			break;
		}
	}
	free(line);
	if (fclose(file) != 0)
		return -1;
	if (!matched) {
		errno = EIO;
		return -1;
	}
	return 0;
}

static int write_command(const char *command)
{
	int fd = open(CONTROL, O_WRONLY);
	if (fd < 0)
		return -1;
	size_t len = strlen(command);
	ssize_t written = write(fd, command, len);
	int saved_errno = errno;
	int close_result = close(fd);
	errno = saved_errno;
	if (written != (ssize_t)len) {
		if (written >= 0)
			errno = EIO;
		return -1;
	}
	return close_result;
}

static int set_site_state(const char *action, const char *expected)
{
	char command[600];
	int len = snprintf(command, sizeof(command), "module %s %s",
			   site_module, action);
	if (len < 0 || (size_t)len >= sizeof(command)) {
		errno = EOVERFLOW;
		return -1;
	}
	if (write_command(command) < 0)
		return -1;
	return expect_state(site_id, expected);
}

FN_TEST(dynamic_debug_control_lists_sites)
{
	TEST_SUCC(find_debug_site());
}
END_TEST()

FN_TEST(dynamic_debug_control_supports_offset_reads)
{
	int fd = TEST_SUCC(open(CONTROL, O_RDONLY));
	char a[32], b[32];
	TEST_RES(read(fd, a, sizeof(a)), _ret == sizeof(a));
	TEST_RES(pread(fd, b, sizeof(b), 0), _ret == sizeof(b));
	TEST_RES(memcmp(a, b, sizeof(a)), _ret == 0);
	TEST_SUCC(close(fd));
}
END_TEST()

FN_TEST(dynamic_debug_control_changes_site_state)
{
	TEST_SUCC(find_debug_site());
	TEST_SUCC(set_site_state("=_", "=_"));
	TEST_SUCC(set_site_state("+ptmfsld", "=pmfsltd"));
	TEST_SUCC(set_site_state("-p", "=mfsltd"));
	TEST_SUCC(set_site_state("+p", "=pmfsltd"));
	TEST_SUCC(set_site_state("=f", "=f"));
	TEST_SUCC(set_site_state("=p", "=p"));
	TEST_SUCC(set_site_state("=_", "=_"));
}
END_TEST()

FN_TEST(dynamic_debug_control_rejects_malformed_command)
{
	int fd = TEST_SUCC(open(CONTROL, O_WRONLY));
	TEST_ERRNO(write(fd, "bogus x +p", 10), EINVAL);
	TEST_ERRNO(write(fd, "line 1 +z", 9), EINVAL);
	TEST_SUCC(close(fd));
}
END_TEST()

FN_TEST(dynamic_debug_control_rejects_oversized_command)
{
	int fd = TEST_SUCC(open(CONTROL, O_WRONLY));
	char too_long[257];
	memset(too_long, 'x', sizeof(too_long));
	TEST_ERRNO(write(fd, too_long, sizeof(too_long)), EINVAL);
	TEST_SUCC(close(fd));
}
END_TEST()

// A process running as an unprivileged UID must not write the control file.
FN_TEST(dynamic_debug_control_restricts_unprivileged_writes)
{
	pid_t child = TEST_SUCC(fork());
	if (child == 0) {
		if (setuid(65534) != 0)
			_exit(1);
		int fd = open(CONTROL, O_WRONLY);
		if (fd >= 0) {
			errno = 0;
			ssize_t result = write(fd, "line 1 +p", 9);
			int saved_errno = errno;
			close(fd);
			_exit(result == -1 && saved_errno == EPERM ? 0 : 1);
		}
		_exit(errno == EACCES || errno == EPERM ? 0 : 1);
	}
	int status;
	TEST_RES(waitpid(child, &status, 0), _ret == child &&
						     WIFEXITED(status) &&
						     WEXITSTATUS(status) == 0);
}
END_TEST()
