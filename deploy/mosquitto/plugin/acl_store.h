#ifndef WHALEREIN_ACL_STORE_H
#define WHALEREIN_ACL_STORE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <time.h>

#define SESSION_ID_SIZE 97
#define MAX_ACL 1024

enum principal_kind {
	KIND_NONE = 0,
	KIND_ACCESS,
	KIND_HOST,
	KIND_DEVICE,
	KIND_PROBE,
	/* Block-set kind for a managed `session:` CONNECT. The connection itself
	 * stays KIND_DEVICE for policy and presence; this kind only lets Access
	 * synchronously deny a session principal whose Device workspace is over
	 * quota before deferred auth would answer 0x87. */
	KIND_SESSION,
};

enum acl_access {
	ACL_WRITE = 1,
	ACL_READ = 2,
	ACL_SUBSCRIBE = 4,
};

struct acl_entry {
	int access;
	uint64_t generation;
	char *host_id; /* NULL means the grant is not host-scoped. */
	char *filter;
};

struct wclient {
	struct wclient *next;
	struct wclient *bucket_next;
	struct wclient *managed_next;
	struct mosquitto *handle; /* Current broker connection identity. */
	char *client_id;
	char *username;
	enum principal_kind kind;
	char *host_id;
	char *device_id;
	char session_id[SESSION_ID_SIZE];
	uint64_t session_revision;
	int64_t session_deadline_ms;
	uint64_t conn_id;
	uint64_t registry_id;
	uint64_t policy_sequence;
	uint64_t seq;
	uint64_t revision;
	/* Cumulative topic plus payload bytes for this connection instance. The
	 * reported copies let a TICK flush emit only connections whose counters
	 * changed. */
	uint64_t usage_in;
	uint64_t usage_out;
	uint64_t usage_reported_in;
	uint64_t usage_reported_out;
	uint64_t usage_sequence;
	bool connected;
	time_t managed_policy_until_ms;
	uint64_t connected_at_ms;
	struct acl_entry *acls;
	size_t acl_count;
};

static inline void safe_free(char **value)
{
	free(*value);
	*value = NULL;
}

/* The plugin serializes client-store access with its policy lock. */
extern struct wclient *clients;
/* Round-robin cursor for usage flushes; maintained under the policy lock. */
extern struct wclient *usage_flush_cursor;
struct wclient *client_find_locked(const char *client_id);
void client_add_locked(struct wclient *client);
struct wclient *managed_find_locked(uint64_t conn_id);
void managed_add_locked(struct wclient *client);
void managed_remove_locked(struct wclient *client);
void client_clear_acls(struct wclient *client);
void client_remove_locked(struct wclient **link);
void clients_free_all_locked(void);
void clear_parsed_acls(struct acl_entry *entries, size_t count);

#endif
