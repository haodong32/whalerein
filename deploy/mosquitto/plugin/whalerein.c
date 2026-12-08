/*
 * WhaleRein Mosquitto broker plugin.
 *
 * The plugin keeps every MQTT decision local: connection admission is
 * validated once per CONNECT against Access and installed as a session-bound
 * policy with a revision and a bounded validity window. Publish, subscribe,
 * delivery and Will checks then read only that local policy. Access manages
 * policy, snapshots and targeted disconnects over the private $CONTROL
 * interface and receives presence notifications on a broker-internal topic.
 *
 * Credential validation is delegated to Access over a bounded private HTTP
 * request from a worker thread so the broker event loop never blocks. The
 * completion is applied from the main thread during MOSQ_EVT_TICK, as required
 * by mosquitto_complete_basic_auth().
 *
 * Control wire format v1 (UTF-8, one field per line, no embedded newlines):
 *
 *   whalerein/1
 *   id <request id>
 *   op <ping|set|remove|deny|kick|snapshot|block set|block clear|...>
 *   ... operation fields, repeated lines for list values
 *
 * Replies are published to whalerein/v1/control/reply and presence/usage
 * notifications to whalerein/v1/control/events. A periodic `event usage`
 * message carries cumulative per-connection byte counters; it never carries
 * topics or payload content.
 */

#include <arpa/inet.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

#include "acl_store.h"
#include "control.h"
#include "http_client.h"
#include "mosquitto.h"
#include "mosquitto/broker.h"
#include "mosquitto/broker_plugin.h"

#define PLUGIN_NAME "whalerein-broker"
#define PLUGIN_VERSION "1.0.0"
#define PROTOCOL_VERSION 1

#define CONTROL_SUBSCRIBE_TOPIC "$CONTROL/whalerein/v1"
#define CONTROL_REQUEST_TOPIC "$CONTROL/whalerein/v1"
#define CONTROL_REPLY_TOPIC "whalerein/v1/control/reply"
#define CONTROL_EVENT_TOPIC "whalerein/v1/control/events"

#define PROP_CONNECTION "whalerein-connection"
#define PROP_MANAGED_ORIGIN "whalerein-managed-origin"
#define PROP_TARGET "whalerein-target"
#define EPOCH_LEN 16
#define CONN_REF_LEN (EPOCH_LEN + 1 + 20)

#define MAX_INFLIGHT 256
#define EVENT_BUFFER 4096
#define USAGE_EVENT_BUFFER 16384
#define USAGE_FLUSH_MAX 128
#define USAGE_FLUSH_INTERVAL_MS 1000
#define USAGE_LINE_MAX (MAX_LINE * 2 + 256)
#define WILL_GRACE_MS 30000
#define DEFAULT_TIMEOUT_MS 500
#define DEFAULT_WORKERS 8
#define DEFAULT_TTL_MS 15000
#define MAX_TTL_MS 120000
#define MAX_SESSION_MS 300000
#define SESSION_SCAN_INTERVAL_MS 100

#ifndef UNUSED
#  define UNUSED(A) (void)(A)
#endif

MOSQUITTO_PLUGIN_DECLARE_VERSION(5);

struct fence {
	struct fence *next;
	char *device_id;
	char *host_id; /* NULL means device-wide */
	uint64_t generation;
	uint64_t order;
};

struct session_fence {
	struct session_fence *next;
	char session_id[SESSION_ID_SIZE];
	int64_t retained_until_ms;
	uint64_t auth_through;
	bool terminal;
};

/* One Access-pushed blocked principal. `until_ms` is an absolute Unix
 * millisecond deadline, so an entry cannot outlive its quota cycle even when
 * Access is unreachable. */
struct blocked_principal {
	struct blocked_principal *next;
	enum principal_kind kind;
	char *id;
	int64_t until_ms;
	uint64_t revision;
};

struct auth_result {
	struct auth_result *next;
	char *client_id;
	int rc; /* MOSQ_ERR_SUCCESS or a denial */
	enum principal_kind kind;
	char *username;
	char *host_id;
	char *device_id;
	char session_id[SESSION_ID_SIZE];
	uint64_t session_revision;
	int64_t session_deadline_ms;
	uint64_t revision;
	bool ready;
	bool completed_auth;
	int64_t queued_ms;
	uint64_t auth_order;
	bool will_allowed;
	char *will_topic;
	struct acl_entry *acls;
	size_t acl_count;
	char error[128];
};

struct auth_job {
	uint64_t auth_order;
	struct auth_job *next;
	char *client_id;
	char *username;
	char *password;
	char *will_topic;
};

struct config {
	char *access_username;
	char *access_password;
	char *auth_url;
	char *auth_token;
	int timeout_ms;
	int workers;
	int ttl_ms;
};

static mosquitto_plugin_id_t *mosq_pid = NULL;
static struct config cfg;

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

/* Guarded by `lock`. */
static struct fence *fences = NULL;
static struct session_fence *session_fences = NULL;
static struct blocked_principal *blocked_principals = NULL;
static size_t blocked_principal_count = 0;
static struct auth_result *completed = NULL;
static struct auth_job *jobs_head = NULL;
static struct auth_job *jobs_tail = NULL;
static size_t inflight = 0;
static uint64_t next_conn_id = 1;
static uint64_t auth_order = 0;
static char broker_epoch[EPOCH_LEN + 1];
static uint64_t next_seq = 1;
static uint64_t next_usage_flush = 1;
struct wclient *usage_flush_cursor;
static uint64_t next_fence_order = 1;
static time_t policy_fresh_until_ms = 0;
static uint64_t applied_revision = 0;

static pthread_t worker_ids[DEFAULT_WORKERS];
static pthread_cond_t jobs_cond = PTHREAD_COND_INITIALIZER;
static int workers_started;
static bool stopping = false;

static int sock_timeout_ms = DEFAULT_TIMEOUT_MS;

/* ------------------------------------------------------------------ */
/* small helpers                                                      */
/* ------------------------------------------------------------------ */

static int64_t now_ms(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_REALTIME, &ts);
	return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static char *dup_string(const char *value)
{
	char *copy;
	size_t len;

	if (!value) {
		return NULL;
	}
	len = strlen(value);
	copy = malloc(len + 1);
	if (!copy) {
		return NULL;
	}
	memcpy(copy, value, len + 1);
	return copy;
}

static bool topic_matches(const char *filter, const char *topic);

/* A broker-process epoch invalidates every connection reference after a broker
 * restart. It is random per process and never persisted. */
static void generate_broker_epoch(void)
{
	unsigned char bytes[EPOCH_LEN / 2];
	ssize_t got = -1;
	int fd;
	size_t i;

	fd = open("/dev/urandom", O_RDONLY);
	if (fd >= 0) {
		got = read(fd, bytes, sizeof(bytes));
		close(fd);
	}
	if (got == (ssize_t)sizeof(bytes)) {
		for (i = 0; i < sizeof(bytes); i++) {
			snprintf(broker_epoch + (i * 2), 3, "%02x", bytes[i]);
		}
		return;
	}
	snprintf(broker_epoch, sizeof(broker_epoch), "%08x%08x",
		 (unsigned int)time(NULL), (unsigned int)getpid());
}

/* <broker-epoch>:<accepted-connection-instance>. */
static void connection_ref(const struct wclient *client, char *out, size_t out_len)
{
	if (!client) {
		snprintf(out, out_len, "%s:0", broker_epoch);
		return;
	}
	snprintf(out, out_len, "%s:%llu", broker_epoch,
		 (unsigned long long)client->conn_id);
}

static bool same_connection(const struct wclient *client, const char *ref)
{
	char expected[CONN_REF_LEN];
	connection_ref(client, expected, sizeof(expected));
	return strcmp(ref, expected) == 0;
}

static bool property_name_is(const mosquitto_property *property, const char *name)
{
	const mosquitto_property *found;
	char *property_name = NULL;
	char *value = NULL;
	bool match = false;

	if (!property || mosquitto_property_identifier(property) != MQTT_PROP_USER_PROPERTY) {
		return false;
	}
	found = mosquitto_property_read_string_pair(property, MQTT_PROP_USER_PROPERTY,
						    &property_name, &value, false);
	if (found == property && property_name) {
		match = strcmp(property_name, name) == 0;
	}
	free(property_name);
	free(value);
	return match;
}

static bool user_property_present(const mosquitto_property *properties, const char *name)
{
	const mosquitto_property *property;

	for (property = properties; property; property = mosquitto_property_next(property)) {
		if (property_name_is(property, name)) {
			return true;
		}
	}
	return false;
}

static bool user_property_value(const mosquitto_property *properties, const char *name,
				char *out, size_t out_len)
{
	const mosquitto_property *property;

	for (property = properties; property; property = mosquitto_property_next(property)) {
		const mosquitto_property *found;
		char *property_name = NULL;
		char *value = NULL;

		if (!property_name_is(property, name)) {
			continue;
		}
		found = mosquitto_property_read_string_pair(property, MQTT_PROP_USER_PROPERTY,
							    &property_name, &value, false);
		if (found == property && value) {
			snprintf(out, out_len, "%s", value);
			free(property_name);
			free(value);
			return true;
		}
		free(property_name);
		free(value);
	}
	return false;
}

static bool query_reply_topic(const char *topic)
{
	return topic_matches("whalerein/v1/h/+/d/+/reply", topic);
}

static bool directed_topic(const char *topic)
{
	/* The device-scoped reply topic is queued at QoS 1: Access names the exact
	 * admitted connection so a same-ID replacement cannot consume a stale
	 * reply. QoS 0 previews are not queued and are scoped by topic plus the
	 * Broker's live grant re-check at delivery. */
	return query_reply_topic(topic);
}

/* MQTT topic-filter match for a concrete topic. */
static bool topic_matches(const char *filter, const char *topic)
{
	const char *f = filter;
	const char *t = topic;

	if (!filter || !topic) {
		return false;
	}
	while (*f) {
		const char *fend = strchr(f, '/');
		const char *tend = strchr(t, '/');
		size_t flen = fend ? (size_t)(fend - f) : strlen(f);
		size_t tlen = tend ? (size_t)(tend - t) : strlen(t);

		if (flen == 1 && f[0] == '#') {
			return true;
		}
		if (flen == 1 && f[0] == '+') {
			if (tlen == 0) {
				return false;
			}
		} else if (flen != tlen || memcmp(f, t, flen) != 0) {
			return false;
		}
		if (!fend && !tend) {
			return true;
		}
		if (!fend || !tend) {
			/* A trailing "/#" also matches the parent level. */
			if (fend && !tend && strcmp(fend, "/#") == 0) {
				return true;
			}
			return false;
		}
		f = fend + 1;
		t = tend + 1;
	}
	return *t == '\0';
}

/* True when every topic matching `requested` also matches `allowed`. */
static bool filter_covers(const char *allowed, const char *requested)
{
	if (strcmp(allowed, requested) == 0) {
		return true;
	}
	if (strcmp(allowed, "#") == 0) {
		return true;
	}
	/* Prefix match for trailing # entries, e.g. "a/+/c/#" covers "a/b/c/d". */
	{
		size_t alen = strlen(allowed);
		size_t rlen = strlen(requested);

		if (alen >= 2 && strcmp(allowed + alen - 2, "/#") == 0 &&
		    rlen >= alen - 1 && strncmp(allowed, requested, alen - 1) == 0) {
			return true;
		}
		if (alen >= 2 && strcmp(allowed + alen - 2, "/+") == 0 &&
		    rlen >= alen - 1 && strncmp(allowed, requested, alen - 2) == 0) {
			return true;
		}
	}
	return false;
}

static struct fence *fence_find_locked(const char *device_id, const char *host_id)
{
	struct fence *fence;

	for (fence = fences; fence; fence = fence->next) {
		if (strcmp(fence->device_id, device_id) != 0) {
			continue;
		}
		if (host_id && fence->host_id && strcmp(fence->host_id, host_id) == 0) {
			return fence;
		}
		if (!host_id && !fence->host_id) {
			return fence;
		}
	}
	return NULL;
}

static struct session_fence *session_fence_locked(const char *id)
{
	struct session_fence *fence;

	for (fence = session_fences; fence; fence = fence->next) {
		if (strcmp(fence->session_id, id) == 0) {
			return fence;
		}
	}
	return NULL;
}

static bool session_fenced_locked(const char *id)
{
	struct session_fence *fence = session_fence_locked(id);
	return fence && fence->terminal;
}

static struct session_fence *ensure_session_fence_locked(const char *id)
{
	struct session_fence *fence = session_fence_locked(id);
	if (fence) {
		return fence;
	}
	fence = calloc(1, sizeof(*fence));
	if (fence) {
		snprintf(fence->session_id, sizeof(fence->session_id), "%s", id);
		fence->next = session_fences;
		session_fences = fence;
	}
	return fence;
}

static bool session_valid_locked(const char *id, int64_t deadline_ms)
{
	return id[0] == '\0' || (deadline_ms > now_ms() && !session_fenced_locked(id));
}

/* Fence generations and stale policy. */
static bool acl_still_valid_locked(const struct wclient *client, const struct acl_entry *entry)
{
	struct fence *device_fence;
	struct fence *host_fence;

	if (!client->device_id) {
		return true;
	}
	device_fence = fence_find_locked(client->device_id, NULL);
	if (device_fence && entry->generation <= device_fence->generation) {
		return false;
	}
	if (entry->host_id) {
		host_fence = fence_find_locked(client->device_id, entry->host_id);
		if (host_fence && entry->generation <= host_fence->generation) {
			return false;
		}
	}
	return true;
}

static bool policy_fresh_locked(void)
{
	return policy_fresh_until_ms > now_ms();
}

static int acl_decide_locked(struct wclient *client, int access, const char *topic)
{
	size_t i;

	if (!client) {
		return MOSQ_ERR_ACL_DENIED;
	}
	if (client->kind == KIND_ACCESS) {
		return MOSQ_ERR_SUCCESS;
	}
	if (!client->connected && client->kind != KIND_DEVICE) {
		return MOSQ_ERR_ACL_DENIED;
	}
	if (!policy_fresh_locked()) {
		return MOSQ_ERR_ACL_DENIED;
	}
	if (client->session_id[0] &&
	    (client->managed_policy_until_ms <= now_ms() ||
	     !session_valid_locked(client->session_id, client->session_deadline_ms))) {
		return MOSQ_ERR_ACL_DENIED;
	}
	/* Control topics are reserved for the internal Access identity. */
	if (strncmp(topic, "$CONTROL/", 9) == 0 || strncmp(topic, "whalerein/v1/control/", 21) == 0) {
		return MOSQ_ERR_ACL_DENIED;
	}
	for (i = 0; i < client->acl_count; i++) {
		const struct acl_entry *entry = &client->acls[i];
		int wanted = access == ACL_SUBSCRIBE ? (ACL_SUBSCRIBE | ACL_READ) : access;

		if (!(entry->access & wanted)) {
			continue;
		}
		if (!acl_still_valid_locked(client, entry)) {
			continue;
		}
		if (access == ACL_READ || access == ACL_WRITE) {
			if (topic_matches(entry->filter, topic)) {
				return MOSQ_ERR_SUCCESS;
			}
		} else if (access == ACL_SUBSCRIBE) {
			if (filter_covers(entry->filter, topic)) {
				return MOSQ_ERR_SUCCESS;
			}
		}
	}
	return MOSQ_ERR_ACL_DENIED;
}

/* ------------------------------------------------------------------ */
/* usage counters and blocked principals                              */
/* ------------------------------------------------------------------ */

/* Topic plus payload bytes, saturating instead of wrapping. */
static void meter_add(uint64_t *counter, size_t topic_len, size_t payload_len)
{
	uint64_t amount = (uint64_t)topic_len + (uint64_t)payload_len;

	if (UINT64_MAX - *counter < amount) {
		*counter = UINT64_MAX;
	} else {
		*counter += amount;
	}
}

static void blocked_principals_purge_locked(int64_t now)
{
	struct blocked_principal **link = &blocked_principals;
	struct blocked_principal *entry;

	while ((entry = *link) != NULL) {
		if (entry->until_ms <= now) {
			*link = entry->next;
			safe_free(&entry->id);
			free(entry);
			blocked_principal_count--;
			continue;
		}
		link = &entry->next;
	}
}

static void blocked_principals_free_all_locked(void)
{
	while (blocked_principals) {
		struct blocked_principal *entry = blocked_principals;

		blocked_principals = entry->next;
		safe_free(&entry->id);
		free(entry);
	}
	blocked_principal_count = 0;
}

static struct blocked_principal *blocked_principal_find_locked(enum principal_kind kind,
							       const char *id)
{
	struct blocked_principal *entry;

	for (entry = blocked_principals; entry; entry = entry->next) {
		if (entry->kind == kind && strcmp(entry->id, id) == 0) {
			return entry;
		}
	}
	return NULL;
}

static bool blocked_principal_remove_locked(enum principal_kind kind, const char *id)
{
	struct blocked_principal **link = &blocked_principals;
	struct blocked_principal *entry;

	while ((entry = *link) != NULL) {
		if (entry->kind == kind && strcmp(entry->id, id) == 0) {
			*link = entry->next;
			safe_free(&entry->id);
			free(entry);
			blocked_principal_count--;
			return true;
		}
		link = &entry->next;
	}
	return false;
}

/* Synchronous CONNECT gate. Expired entries are ignored even before the next
 * TICK purge, so a block never outlives its absolute deadline. */
static bool blocked_principal_active_locked(enum principal_kind kind, const char *id)
{
	struct blocked_principal *entry;

	if (kind != KIND_HOST && kind != KIND_DEVICE && kind != KIND_SESSION) {
		return false;
	}
	for (entry = blocked_principals; entry; entry = entry->next) {
		if (entry->kind == kind && strcmp(entry->id, id) == 0) {
			return entry->until_ms > now_ms();
		}
	}
	return false;
}

/*
 * One bounded usage event, flushed from TICK:
 *
 *   whalerein/1
 *   event usage
 *   epoch <broker epoch>
 *   flush <monotonic flush sequence>
 *   meter <host|device> <host id|-> <device id|-> <conn id> <epoch:conn id> \
 *         <in bytes> <out bytes> <per-connection sequence>
 *   ...
 *   count <meter line count>
 *
 * Only connections whose cumulative counters changed since the previous flush
 * are listed. The line count and the payload are bounded; any remaining dirty
 * connection is emitted by a later flush. Topics and payload content are never
 * included.
 */
static void flush_usage_locked(int64_t now)
{
	char *payload;
	char line[USAGE_LINE_MAX];
	size_t used;
	size_t lines = 0;
	struct wclient *flushed[USAGE_FLUSH_MAX];
	struct wclient *client;
	int len;

	UNUSED(now);

	payload = malloc(USAGE_EVENT_BUFFER);
	if (!payload) {
		return;
	}
	len = snprintf(payload, USAGE_EVENT_BUFFER,
		       "whalerein/1\n"
		       "event usage\n"
		       "epoch %s\n"
		       "flush %llu\n",
		       broker_epoch, (unsigned long long)next_usage_flush);
	if (len <= 0 || (size_t)len >= USAGE_EVENT_BUFFER) {
		free(payload);
		return;
	}
	used = (size_t)len;
	{
		struct wclient *start = usage_flush_cursor ? usage_flush_cursor : clients;
		struct wclient *next;

		if (!start) {
			free(payload);
			return;
		}
		client = start;
		for (;;) {
			char ref[CONN_REF_LEN];
			size_t line_len;

			if (client->kind != KIND_HOST && client->kind != KIND_DEVICE) {
				next = client->next ? client->next : clients;
				if (next == start || lines >= USAGE_FLUSH_MAX) {
					usage_flush_cursor = next;
					break;
				}
				client = next;
				continue;
			}
			if (client->usage_in == client->usage_reported_in &&
			    client->usage_out == client->usage_reported_out) {
				next = client->next ? client->next : clients;
				if (next == start || lines >= USAGE_FLUSH_MAX) {
					usage_flush_cursor = next;
					break;
				}
				client = next;
				continue;
			}
			connection_ref(client, ref, sizeof(ref));
			line_len = (size_t)snprintf(line, sizeof(line),
						    "meter %s %s %s %llu %s %llu %llu %llu\n",
						    client->kind == KIND_HOST ? "host" : "device",
						    client->host_id && client->host_id[0] ? client->host_id : "-",
						    client->device_id && client->device_id[0] ? client->device_id : "-",
						    (unsigned long long)client->conn_id, ref,
						    (unsigned long long)client->usage_in,
						    (unsigned long long)client->usage_out,
						    (unsigned long long)(client->usage_sequence + 1));
			if (line_len >= sizeof(line)) {
				mosquitto_log_printf(MOSQ_LOG_WARNING,
						     "whalerein: usage line exceeds bound for %s", client->client_id);
				next = client->next ? client->next : clients;
				if (next == start || lines >= USAGE_FLUSH_MAX) {
					usage_flush_cursor = next;
					break;
				}
				client = next;
				continue;
			}
			/* Reserve room for the trailing count line. */
			if (used + line_len + 32 > USAGE_EVENT_BUFFER) {
				usage_flush_cursor = client;
				break;
			}
			memcpy(payload + used, line, line_len);
			used += line_len;
			flushed[lines++] = client;
			next = client->next ? client->next : clients;
			if (next == start || lines >= USAGE_FLUSH_MAX) {
				usage_flush_cursor = next;
				break;
			}
			client = next;
		}
	}
	if (lines == 0) {
		free(payload);
		return;
	}
	len = snprintf(payload + used, USAGE_EVENT_BUFFER - used, "count %zu\n", lines);
	if (len <= 0 || (size_t)len >= USAGE_EVENT_BUFFER - used) {
		free(payload);
		return;
	}
	used += (size_t)len;
	if (mosquitto_broker_publish_copy(NULL, CONTROL_EVENT_TOPIC, (int)used, payload, 1, false, NULL) !=
	    MOSQ_ERR_SUCCESS) {
		/* Leave the counters dirty so the next TICK retries the same bytes
		 * under a fresh flush sequence. Losing a publish must not silently
		 * drop metered traffic. */
		mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: usage event publish failed; counters kept for retry");
		free(payload);
		return;
	}
	next_usage_flush++;
	for (size_t i = 0; i < lines; i++) {
		flushed[i]->usage_sequence++;
		flushed[i]->usage_reported_in = flushed[i]->usage_in;
		flushed[i]->usage_reported_out = flushed[i]->usage_out;
	}
	free(payload);
}

/* ------------------------------------------------------------------ */
/* broker-originated publications                                     */
/* ------------------------------------------------------------------ */

static void publish_event_locked(uint64_t seq, const char *type, struct wclient *client,
				 const char *client_id, const char *kind, const char *host_id,
				 const char *device_id, uint64_t conn_id, int reason)
{
	char payload[EVENT_BUFFER];
	int len;
	int rc;

	{
		char ref[CONN_REF_LEN];

		connection_ref(client, ref, sizeof(ref));
		len = snprintf(payload, sizeof(payload),
			       "whalerein/1\n"
			       "seq %llu\n"
			       "epoch %s\n"
			       "event %s\n"
			       "client %s\n"
			       "kind %s\n"
			       "host %s\n"
			       "device %s\n"
			       "session %s\n"
			       "conn %llu\n"
			       "ref %s\n"
			       "at %lld\n"
			       "reason %d\n",
			       (unsigned long long)seq, broker_epoch, type,
			       client_id ? client_id : "",
			       kind ? kind : "",
			       host_id ? host_id : "",
			       device_id ? device_id : "",
			       client ? client->session_id : "",
			       (unsigned long long)conn_id, ref,
			       (long long)now_ms(), reason);
	}
	if (len <= 0 || (size_t)len >= sizeof(payload)) {
		return;
	}
	rc = mosquitto_broker_publish_copy(NULL, CONTROL_EVENT_TOPIC, len, payload, 1, false, NULL);
	if (rc != MOSQ_ERR_SUCCESS) {
		mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: presence event publish failed: %d", rc);
	}
}

static void publish_reply(const char *request_id, const char *body)
{
	char *payload;
	int len;

	payload = malloc(AUTH_RESPONSE_MAX);
	if (!payload) {
		return;
	}
	len = snprintf(payload, AUTH_RESPONSE_MAX,
		       "whalerein/1\n"
		       "id %s\n"
		       "%s",
		       request_id ? request_id : "", body ? body : "ok\n");
	if (len > 0 && (size_t)len < AUTH_RESPONSE_MAX) {
		if (mosquitto_broker_publish_copy(NULL, CONTROL_REPLY_TOPIC, len, payload, 1, false, NULL) != MOSQ_ERR_SUCCESS) {
			mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: control reply publish failed");
		}
	}
	free(payload);
}

/* ------------------------------------------------------------------ */
/* control operations                                                 */
/* ------------------------------------------------------------------ */

static void set_reply_error(char *body, size_t body_len, const char *code, const char *detail)
{
	snprintf(body, body_len, "error %s %s\n", code, detail ? detail : "");
}

/* Applies a policy.set for an existing connection. */
static void handle_set(struct request *request, char *body, size_t body_len)
{
	char client_id[MAX_LINE];
	char kind[32];
	char host_id[MAX_LINE];
	char device_id[MAX_LINE];
	char ref[CONN_REF_LEN];
	char session[SESSION_ID_SIZE];
	uint64_t session_revision = 0, deadline = 0, policy_sequence = 0;
	bool have_ref, managed;
	uint64_t revision = 0;
	uint64_t ttl = 0;
	struct acl_entry acls[MAX_ACL];
	struct acl_entry *installed = NULL;
	size_t acl_count = 0;
	bool have_client;
	bool have_kind;
	struct wclient *client;
	enum principal_kind parsed_kind = KIND_NONE;
	size_t i;

	have_client = line_value(request, "client", client_id, sizeof(client_id));
	have_kind = line_value(request, "kind", kind, sizeof(kind));
	if (!have_client || !have_kind || !line_uint(request, "revision", &revision, true) ||
	    !line_uint(request, "ttl", &ttl, true)) {
		set_reply_error(body, body_len, "invalid_argument", "missing client, kind, revision or ttl");
		return;
	}
	if (filter_has_control_chars(client_id) || filter_has_control_chars(kind)) {
		set_reply_error(body, body_len, "invalid_argument", "invalid identity");
		return;
	}
	if (strcmp(kind, "host") == 0) {
		parsed_kind = KIND_HOST;
	} else if (strcmp(kind, "device") == 0) {
		parsed_kind = KIND_DEVICE;
	} else if (strcmp(kind, "probe") == 0) {
		parsed_kind = KIND_PROBE;
	} else {
		set_reply_error(body, body_len, "invalid_argument", "unknown kind");
		return;
	}
	if (ttl < 1000 || ttl > MAX_TTL_MS) {
		set_reply_error(body, body_len, "invalid_argument", "ttl out of range");
		return;
	}
	if (!line_value(request, "host", host_id, sizeof(host_id))) {
		host_id[0] = '\0';
	}
	if (!line_value(request, "device", device_id, sizeof(device_id))) {
		device_id[0] = '\0';
	}
	if ((host_id[0] && filter_has_control_chars(host_id)) ||
	    (device_id[0] && filter_has_control_chars(device_id))) {
		set_reply_error(body, body_len, "invalid_argument", "invalid scope");
		return;
	}
	if (!parse_acl_lines(request, acls, &acl_count, revision)) {
		clear_parsed_acls(acls, acl_count);
		set_reply_error(body, body_len, "invalid_argument", "invalid acl entry");
		return;
	}

	have_ref = line_value(request, "ref", ref, sizeof(ref));
	pthread_mutex_lock(&lock);
	client = client_find_locked(client_id);
	if (!client || !client->connected || (have_ref && !same_connection(client, ref))) {
		clear_parsed_acls(acls, acl_count);
		pthread_mutex_unlock(&lock);
		if (have_ref) {
			snprintf(body, body_len, "ok\nabsent 1\nseq %llu\n", (unsigned long long)next_seq);
		} else {
			set_reply_error(body, body_len, "not_found", "client not connected");
		}
		return;
	}
	managed = client->session_id[0] != '\0';
	if (managed && (!have_ref || parsed_kind != KIND_DEVICE || client->kind != KIND_DEVICE ||
	    !client->device_id || strcmp(device_id, client->device_id) != 0 ||
	    !line_value(request, "session", session, sizeof(session)) ||
	    strcmp(session, client->session_id) != 0 ||
	    !line_uint(request, "session_revision", &session_revision, true) ||
	    !line_uint(request, "policy_sequence", &policy_sequence, true) ||
	    !line_uint(request, "deadline_ms", &deadline, true) ||
	    deadline <= (uint64_t)now_ms() || deadline > (uint64_t)(now_ms() + MAX_SESSION_MS + 30000))) {
		clear_parsed_acls(acls, acl_count);
		pthread_mutex_unlock(&lock);
		set_reply_error(body, body_len, "invalid_argument", "invalid managed policy scope or deadline");
		return;
	}
	if (managed && (policy_sequence != client->policy_sequence ||
	    client->managed_policy_until_ms <= now_ms() ||
	    !session_valid_locked(client->session_id, client->session_deadline_ms) ||
	    session_revision < client->session_revision ||
	    (session_revision == client->session_revision &&
	     deadline < (uint64_t)client->session_deadline_ms))) {
		clear_parsed_acls(acls, acl_count);
		pthread_mutex_unlock(&lock);
		snprintf(body, body_len, "ok\nstale 1\nseq %llu\n", (unsigned long long)next_seq);
		return;
	}
	if (!managed && revision <= client->revision) {
		clear_parsed_acls(acls, acl_count);
		pthread_mutex_unlock(&lock);
		snprintf(body, body_len, "ok\nstale 1\nseq %llu\n",
			 (unsigned long long)next_seq);
		return;
	}
	if (acl_count > 0) {
		installed = malloc(acl_count * sizeof(*installed));
		if (!installed) {
			pthread_mutex_unlock(&lock);
			clear_parsed_acls(acls, acl_count);
			set_reply_error(body, body_len, "unavailable", "cannot allocate policy");
			return;
		}
	}
	client_clear_acls(client);
	client->acls = installed;
	for (i = 0; i < acl_count; i++) {
		if ((client->session_id[0] && !acls[i].host_id) ||
		    !acl_still_valid_locked(client, &acls[i])) {
			clear_parsed_acls(&acls[i], 1);
			continue;
		}
		client->acls[client->acl_count++] = acls[i];
	}
	client->kind = parsed_kind;
	safe_free(&client->host_id);
	safe_free(&client->device_id);
	client->host_id = host_id[0] ? dup_string(host_id) : NULL;
	client->device_id = device_id[0] ? dup_string(device_id) : NULL;
	client->revision = revision;
	if (managed) {
		client->session_revision = session_revision;
		client->session_deadline_ms = (int64_t)deadline;
		client->managed_policy_until_ms = now_ms() + (time_t)ttl;
		client->policy_sequence++;
	}
	if (revision > applied_revision) {
		applied_revision = revision;
	}
	snprintf(body, body_len, "ok\nrevision %llu\nseq %llu\n",
		 (unsigned long long)revision, (unsigned long long)next_seq);
	pthread_mutex_unlock(&lock);
}

static void handle_remove(struct request *request, char *body, size_t body_len)
{
	char client_id[MAX_LINE];
	char kick[16];
	char ref[CONN_REF_LEN];
	bool have_ref;
	struct wclient *client;
	uint64_t conn_id = 0;
	uint64_t fence_conn = 0;
	bool have_conn;

	if (!line_value(request, "client", client_id, sizeof(client_id))) {
		set_reply_error(body, body_len, "invalid_argument", "missing client");
		return;
	}
	if (!line_value(request, "kick", kick, sizeof(kick))) {
		kick[0] = '\0';
	}
	{
		char conn_value[64];

		have_conn = line_value(request, "conn", conn_value, sizeof(conn_value)) &&
			    line_uint(request, "conn", &fence_conn, true);
	}
	have_ref = line_value(request, "ref", ref, sizeof(ref));
	pthread_mutex_lock(&lock);
	client = client_find_locked(client_id);
	if (!client || (have_conn && client->conn_id != fence_conn) ||
	    (have_ref && !same_connection(client, ref))) {
		pthread_mutex_unlock(&lock);
		snprintf(body, body_len, "ok\nabsent 1\nseq %llu\n", (unsigned long long)next_seq);
		return;
	}
	if (client->session_id[0]) {
		struct session_fence *fence = ensure_session_fence_locked(client->session_id);
		if (!fence) {
			pthread_mutex_unlock(&lock);
			set_reply_error(body, body_len, "internal", "cannot fence pending authentication");
			return;
		}
		/* The authorization of an already queued CONNECT can be older than
		 * this suspension. New CONNECTs still get a fresh policy decision. */
		fence->auth_through = auth_order;
		int64_t expiry = now_ms() + (int64_t)MAX_INFLIGHT * cfg.timeout_ms + 30000;
		if (expiry > fence->retained_until_ms) {
			fence->retained_until_ms = expiry;
		}
	}
	conn_id = client->conn_id;
	client_clear_acls(client);
	client->revision = 0;
	client->kind = KIND_NONE;
	client->managed_policy_until_ms = 0;
	pthread_mutex_unlock(&lock);
	if (strcmp(kick, "1") == 0) {
		mosquitto_kick_client_by_clientid(client_id, false);
	}
	snprintf(body, body_len, "ok\nconn %llu\nseq %llu\n",
		 (unsigned long long)conn_id, (unsigned long long)next_seq);
}

static void handle_deny(struct request *request, char *body, size_t body_len)
{
	char device_id[MAX_LINE];
	char host_id[MAX_LINE];
	char kick[16];
	uint64_t generation = 0;
	uint64_t order = 0;
	uint64_t matched = 0;
	uint64_t fence_conn = 0;
	bool have_host;
	bool have_conn;
	struct fence *fence;
	struct wclient *client;
	char kick_ids[16][128];
	size_t kick_count = 0;
	size_t i;

	if (!line_value(request, "device", device_id, sizeof(device_id)) ||
	    !line_uint(request, "generation", &generation, true)) {
		set_reply_error(body, body_len, "invalid_argument", "missing device or generation");
		return;
	}
	have_host = line_value(request, "host", host_id, sizeof(host_id));
	{
		char conn_value[64];

		have_conn = line_value(request, "conn", conn_value, sizeof(conn_value)) &&
			    line_uint(request, "conn", &fence_conn, true);
	}
	if (!line_value(request, "kick", kick, sizeof(kick))) {
		kick[0] = '\0';
	}
	if (filter_has_control_chars(device_id) || (have_host && filter_has_control_chars(host_id))) {
		set_reply_error(body, body_len, "invalid_argument", "invalid scope");
		return;
	}

	pthread_mutex_lock(&lock);
	fence = fence_find_locked(device_id, have_host ? host_id : NULL);
	if (!fence) {
		fence = calloc(1, sizeof(*fence));
		if (!fence) {
			pthread_mutex_unlock(&lock);
			set_reply_error(body, body_len, "internal", "out of memory");
			return;
		}
		fence->device_id = dup_string(device_id);
		fence->host_id = have_host ? dup_string(host_id) : NULL;
		fence->generation = generation;
		fence->order = ++next_fence_order;
		fence->next = fences;
		fences = fence;
	} else if (generation > fence->generation) {
		fence->generation = generation;
	}
	order = fence->order;
	/* Remove fenced entries from live policies and count affected clients. */
	for (client = clients; client; client = client->next) {
		bool affected = false;
		bool scope_match = false;

		if (!client->device_id || strcmp(client->device_id, device_id) != 0) {
			continue;
		}
		if (have_conn && client->conn_id != fence_conn) {
			continue;
		}
		for (i = 0; i < client->acl_count; i++) {
			if (have_host) {
				if (!client->acls[i].host_id || strcmp(client->acls[i].host_id, host_id) != 0) {
					continue;
				}
			}
			if (client->acls[i].generation <= generation) {
				affected = true;
				scope_match = true;
				break;
			}
			scope_match = true;
		}
		if (!affected) {
			/*
			 * A fenced revision with no stale entry still counts as an
			 * applied scope: the connection policy is fenced for future
			 * installs even when this connection holds newer authority.
			 */
			(void)scope_match;
			continue;
		}
		matched++;
		for (i = client->acl_count; i > 0; i--) {
			size_t index = i - 1;

			if (have_host) {
				if (!client->acls[index].host_id || strcmp(client->acls[index].host_id, host_id) != 0) {
					continue;
				}
			}
			if (client->acls[index].generation <= generation) {
				safe_free(&client->acls[index].filter);
				safe_free(&client->acls[index].host_id);
				client->acl_count--;
				if (index != client->acl_count) {
					client->acls[index] = client->acls[client->acl_count];
					memset(&client->acls[client->acl_count], 0, sizeof(struct acl_entry));
				}
			}
		}
		if (strcmp(kick, "1") == 0 && client->connected && kick_count < 16) {
			/* Kick only when no Host-scoped authority remains. One device
			 * connection can carry grants for several Hosts; revoking one Host
			 * must not disconnect a connection that still holds another Host's
			 * live authority. Device-wide entries (the owner's Will topic) do
			 * not represent Host authority. */
			size_t remaining_hosts = 0;

			for (i = 0; i < client->acl_count; i++) {
				if (client->acls[i].host_id && acl_still_valid_locked(client, &client->acls[i])) {
					remaining_hosts++;
				}
			}
			if (remaining_hosts == 0) {
				snprintf(kick_ids[kick_count], sizeof(kick_ids[0]), "%s", client->client_id);
				kick_count++;
			}
		}
	}
	pthread_mutex_unlock(&lock);

	for (i = 0; i < kick_count; i++) {
		mosquitto_kick_client_by_clientid(kick_ids[i], false);
	}
	snprintf(body, body_len, "ok\napplied_generation %llu\norder %llu\nmatched %llu\nseq %llu\n",
		 (unsigned long long)generation, (unsigned long long)order,
		 (unsigned long long)matched, (unsigned long long)next_seq);
}

/* Counts entries that would add a new principal, ignoring duplicates in the
 * request and principals already present. Only used when the cheap upper bound
 * says the set could exceed its cap. */
static size_t block_entries_new_count(const struct block_entry *entries, size_t count, int64_t now)
{
	size_t new_count = 0;
	size_t i;
	size_t j;

	for (i = 0; i < count; i++) {
		bool duplicate = false;

		if (entries[i].until_ms <= now ||
		    blocked_principal_find_locked(entries[i].kind, entries[i].id)) {
			continue;
		}
		for (j = 0; j < i; j++) {
			if (entries[j].kind == entries[i].kind &&
			    strcmp(entries[j].id, entries[i].id) == 0) {
				duplicate = true;
				break;
			}
		}
		if (!duplicate) {
			new_count++;
		}
	}
	return new_count;
}

/*
 * Applies `op block set` / `op block clear`.
 *
 * `set` upserts each principal whose revision is not older than the stored
 * revision; an entry whose `until` has already passed removes the stored
 * entry. `clear` without principal lines removes the whole set; with lines it
 * removes only principals whose stored revision is not newer than the line's
 * revision. Absent lines are never touched by `set`.
 */
static void handle_block(struct request *request, char *body, size_t body_len, bool clear)
{
	struct block_entry *entries;
	size_t count = 0;
	size_t applied = 0;
	size_t i;
	uint64_t revision = 0;
	int64_t now = now_ms();

	entries = calloc(MAX_BLOCKED, sizeof(*entries));
	if (!entries) {
		set_reply_error(body, body_len, "internal", "out of memory");
		return;
	}
	if (!parse_block_lines(request, entries, &count)) {
		clear_parsed_blocks(entries, count);
		free(entries);
		set_reply_error(body, body_len, "invalid_argument", "invalid principal entry");
		return;
	}
	pthread_mutex_lock(&lock);
	blocked_principals_purge_locked(now);
	if (clear) {
		if (count == 0) {
			applied = blocked_principal_count;
			blocked_principals_free_all_locked();
		} else {
			for (i = 0; i < count; i++) {
				struct blocked_principal *stored;

				if (entries[i].revision > revision) {
					revision = entries[i].revision;
				}
				stored = blocked_principal_find_locked(entries[i].kind, entries[i].id);
				/* A stale clear cannot revoke a newer block. */
				if (!stored || stored->revision > entries[i].revision) {
					continue;
				}
				if (blocked_principal_remove_locked(entries[i].kind, entries[i].id)) {
					applied++;
				}
			}
		}
	} else {
		if (blocked_principal_count + count > MAX_BLOCKED &&
		    blocked_principal_count + block_entries_new_count(entries, count, now) > MAX_BLOCKED) {
			pthread_mutex_unlock(&lock);
			clear_parsed_blocks(entries, count);
			free(entries);
			set_reply_error(body, body_len, "unavailable", "blocked set is full");
			return;
		}
		for (i = 0; i < count; i++) {
			struct blocked_principal *stored;

			if (entries[i].revision > revision) {
				revision = entries[i].revision;
			}
			stored = blocked_principal_find_locked(entries[i].kind, entries[i].id);
			if (entries[i].until_ms <= now) {
				/* An expired entry is an idempotent unblock request. */
				if (stored && stored->revision <= entries[i].revision &&
				    blocked_principal_remove_locked(entries[i].kind, entries[i].id)) {
					applied++;
				}
				continue;
			}
			if (stored) {
				if (entries[i].revision < stored->revision) {
					continue;
				}
				stored->until_ms = entries[i].until_ms;
				stored->revision = entries[i].revision;
				applied++;
				continue;
			}
			stored = calloc(1, sizeof(*stored));
			if (!stored) {
				set_reply_error(body, body_len, "internal", "out of memory");
				goto done;
			}
			stored->id = entries[i].id;
			entries[i].id = NULL;
			stored->kind = entries[i].kind;
			stored->until_ms = entries[i].until_ms;
			stored->revision = entries[i].revision;
			stored->next = blocked_principals;
			blocked_principals = stored;
			blocked_principal_count++;
			applied++;
		}
	}
	snprintf(body, body_len, "ok\napplied %zu\nentries %zu\nrevision %llu\n",
		 applied, blocked_principal_count, (unsigned long long)revision);
done:
	pthread_mutex_unlock(&lock);
	clear_parsed_blocks(entries, count);
	free(entries);
}

static void handle_kick(struct request *request, char *body, size_t body_len)
{
	char client_id[MAX_LINE];
	char username[MAX_LINE];
	uint64_t fence_conn = 0;
	bool have_conn;
	bool absent = false;
	int rc = MOSQ_ERR_NOT_FOUND;

	if (line_value(request, "client", client_id, sizeof(client_id))) {
		{
			char conn_value[64];

			have_conn = line_value(request, "conn", conn_value, sizeof(conn_value)) &&
				    line_uint(request, "conn", &fence_conn, true);
		}
		if (have_conn) {
			struct wclient *client;

			pthread_mutex_lock(&lock);
			client = client_find_locked(client_id);
			absent = !client || client->conn_id != fence_conn;
			pthread_mutex_unlock(&lock);
		}
		if (!absent) {
			rc = mosquitto_kick_client_by_clientid(client_id, false);
		}
	} else if (line_value(request, "username", username, sizeof(username))) {
		rc = mosquitto_kick_client_by_username(username, false);
	} else {
		set_reply_error(body, body_len, "invalid_argument", "missing client or username");
		return;
	}
	if (rc != MOSQ_ERR_SUCCESS) {
		snprintf(body, body_len, "ok\nabsent 1\nseq %llu\n", (unsigned long long)next_seq);
		return;
	}
	snprintf(body, body_len, "ok\nseq %llu\n", (unsigned long long)next_seq);
}

/* Session controls never act on a Device username. A terminal fence is
 * retained long enough to cover any queued authentication and its permit. */
static void handle_end_session(struct request *request, char *body, size_t body_len)
{
	char id[SESSION_ID_SIZE];
	char username[SESSION_ID_SIZE + 8];
	struct session_fence *fence;
	int rc;

	if (!line_value(request, "session", id, sizeof(id)) || filter_has_control_chars(id)) {
		set_reply_error(body, body_len, "invalid_argument", "missing session");
		return;
	}
	pthread_mutex_lock(&lock);
	if (!session_fenced_locked(id)) {
		fence = ensure_session_fence_locked(id);
		if (!fence) {
			pthread_mutex_unlock(&lock);
			set_reply_error(body, body_len, "internal", "out of memory");
			return;
		}
		fence->terminal = true;
		int64_t expiry = now_ms() + MAX_SESSION_MS + 30000;
		if (expiry > fence->retained_until_ms) {
			fence->retained_until_ms = expiry;
		}
	}
	pthread_mutex_unlock(&lock);
	snprintf(username, sizeof(username), "session:%s", id);
	rc = mosquitto_kick_client_by_username(username, false);
	if (rc != MOSQ_ERR_SUCCESS && rc != MOSQ_ERR_NOT_FOUND) {
		set_reply_error(body, body_len, "internal", "could not close managed session");
		return;
	}
	snprintf(body, body_len, "ok\n");
}

static void handle_renew_session(struct request *request, char *body, size_t body_len)
{
	char id[SESSION_ID_SIZE];
	uint64_t revision, deadline;
	struct wclient *client;
	struct auth_result *result;

	if (!line_value(request, "session", id, sizeof(id)) ||
	    !line_uint(request, "session_revision", &revision, true) ||
	    !line_uint(request, "deadline_ms", &deadline, true) ||
	    deadline > (uint64_t)(now_ms() + MAX_SESSION_MS + 30000)) {
		set_reply_error(body, body_len, "invalid_argument", "invalid session renewal");
		return;
	}
	pthread_mutex_lock(&lock);
	if (!session_fenced_locked(id)) {
		for (client = clients; client; client = client->next) {
			if (client->connected && strcmp(client->session_id, id) == 0 &&
			    revision > client->session_revision) {
				client->session_revision = revision;
				client->session_deadline_ms = (int64_t)deadline;
			}
		}
		for (result = completed; result; result = result->next) {
			if (strcmp(result->session_id, id) == 0 && revision > result->session_revision) {
				result->session_revision = revision;
				result->session_deadline_ms = (int64_t)deadline;
			}
		}
	}
	pthread_mutex_unlock(&lock);
	snprintf(body, body_len, "ok\n");
}

static size_t snapshot_line(char *out, size_t out_len, const struct wclient *client, uint64_t seq)
{
	char ref[CONN_REF_LEN];

	connection_ref(client, ref, sizeof(ref));
	return (size_t)snprintf(out, out_len,
				"client %s %s %s %s %llu %llu %s %llu %lld %s %s %llu\n",
				client->client_id,
				client->kind == KIND_HOST ? "host" :
				client->kind == KIND_DEVICE ? "device" :
				client->kind == KIND_PROBE ? "probe" : "none",
				client->host_id ? client->host_id : "",
				client->device_id ? client->device_id : "",
				(unsigned long long)client->conn_id,
				(unsigned long long)client->revision,
				client->connected ? "connected" : "offline",
				(unsigned long long)seq,
				(long long)client->connected_at_ms,
				client->session_id[0] ? client->session_id : "-",
				ref, (unsigned long long)client->policy_sequence);
}

/* Registry order is independent of the connection reference. Reconnects
 * therefore do not move entries between pages. */
static void handle_snapshot(struct request *request, char *body, size_t body_len, bool managed)
{
	struct wclient *client;
	uint64_t before = UINT64_MAX, last = 0;
	size_t used, count = 0;
	size_t room = body_len - 64;
	uint64_t seq;

	if (!line_uint(request, "before", &before, false) || before == 0) {
		set_reply_error(body, body_len, "invalid_argument", "invalid snapshot cursor");
		return;
	}
	pthread_mutex_lock(&lock);
	seq = next_seq - 1;
	used = (size_t)snprintf(body, body_len,
		"ok\nseq %llu\nepoch %s\nrevision %llu\nsession_capability 1\nmanaged_policy_lease 1\n",
		(unsigned long long)seq, broker_epoch, (unsigned long long)applied_revision);
	for (client = clients; client; client = client->next) {
		size_t written;
		if (!client->connected || client->registry_id >= before ||
		    (managed && !client->session_id[0])) {
			continue;
		}
		written = count < 64 ? snapshot_line(body + used, room - used, client, seq) : room;
		if (written >= room - used) {
			if (last) {
				snprintf(body + used, body_len - used, "before %llu\n", (unsigned long long)last);
			} else {
				set_reply_error(body, body_len, "unavailable", "snapshot row exceeds reply budget");
			}
			break;
		}
		used += written;
		last = client->registry_id;
		count++;
	}
	pthread_mutex_unlock(&lock);
}

static void handle_ping(struct request *request, char *body, size_t body_len)
{
	uint64_t revision = 0;
	char epoch[EPOCH_LEN + 1];
	if (line_value(request, "epoch", epoch, sizeof(epoch)) && strcmp(epoch, broker_epoch) != 0) {
		set_reply_error(body, body_len, "unavailable", "broker epoch changed");
		return;
	}
	line_uint(request, "revision", &revision, false);
	pthread_mutex_lock(&lock);
	policy_fresh_until_ms = now_ms() + cfg.ttl_ms;
	if (revision > applied_revision) {
		applied_revision = revision;
	}
	snprintf(body, body_len, "ok\nrevision %llu\nseq %llu\n",
		 (unsigned long long)applied_revision, (unsigned long long)next_seq);
	pthread_mutex_unlock(&lock);
}

static void handle_control(const struct mosquitto_evt_control *ed)
{
	struct request request;
	char *body;
	char id[128];
	char op[32];
	const char *username;
	struct mosquitto *client;

	if (!ed || !ed->payload || ed->payloadlen == 0) {
		return;
	}
	client = ed->client;
	username = client ? mosquitto_client_username(client) : NULL;
	if (!username || !cfg.access_username || strcmp(username, cfg.access_username) != 0) {
		mosquitto_log_printf(MOSQ_LOG_WARNING, "whalerein: control request from a non-Access principal rejected");
		return;
	}
	body = malloc(AUTH_RESPONSE_MAX);
	if (!body) {
		publish_reply("unknown", "error internal out_of_memory\n");
		return;
	}
	if (!request_init(&request, ed->payload, ed->payloadlen)) {
		publish_reply("unknown", "error invalid_argument malformed request\n");
		free(body);
		return;
	}
	if (!line_value(&request, "id", id, sizeof(id)) ||
	    !line_value(&request, "op", op, sizeof(op))) {
		publish_reply("unknown", "error invalid_argument missing id or op\n");
		request_free(&request);
		free(body);
		return;
	}
	if (strcmp(op, "snapshot") == 0) {
		handle_snapshot(&request, body, AUTH_RESPONSE_MAX, false);
	} else if (strcmp(op, "managed_snapshot") == 0) {
		handle_snapshot(&request, body, AUTH_RESPONSE_MAX, true);
	} else if (strcmp(op, "ping") == 0) {
		handle_ping(&request, body, AUTH_RESPONSE_MAX);
	} else if (strcmp(op, "set") == 0) {
		handle_set(&request, body, AUTH_RESPONSE_MAX);
	} else if (strcmp(op, "remove") == 0) {
		handle_remove(&request, body, AUTH_RESPONSE_MAX);
	} else if (strcmp(op, "deny") == 0) {
		handle_deny(&request, body, AUTH_RESPONSE_MAX);
	} else if (strcmp(op, "kick") == 0) {
		handle_kick(&request, body, AUTH_RESPONSE_MAX);
	} else if (strcmp(op, "end_session") == 0) {
		handle_end_session(&request, body, AUTH_RESPONSE_MAX);
	} else if (strcmp(op, "renew_session") == 0) {
		handle_renew_session(&request, body, AUTH_RESPONSE_MAX);
	} else if (strcmp(op, "block set") == 0) {
		handle_block(&request, body, AUTH_RESPONSE_MAX, false);
	} else if (strcmp(op, "block clear") == 0) {
		handle_block(&request, body, AUTH_RESPONSE_MAX, true);
	} else {
		set_reply_error(body, AUTH_RESPONSE_MAX, "invalid_argument", "unknown op");
	}
	publish_reply(id, body);
	request_free(&request);
	free(body);
}

/* ------------------------------------------------------------------ */
/* deferred authentication                                            */
/* ------------------------------------------------------------------ */

static void result_free(struct auth_result *result)
{
	safe_free(&result->client_id);
	safe_free(&result->username);
	safe_free(&result->host_id);
	safe_free(&result->device_id);
	safe_free(&result->will_topic);
	clear_parsed_acls(result->acls, result->acl_count);
	free(result->acls);
	free(result);
}

static struct auth_result *result_parse(const char *client_id, const char *body, int http_rc)
{
	struct auth_result *result;
	char *copy;
	char *line;
	char *save = NULL;
	bool first = true;
	bool ok = false;

	result = calloc(1, sizeof(*result));
	if (!result) {
		return NULL;
	}
	result->rc = MOSQ_ERR_AUTH;
	result->client_id = dup_string(client_id);
	result->acls = calloc(MAX_ACL, sizeof(*result->acls));
	if (!result->client_id || !result->acls) {
		result_free(result);
		return NULL;
	}
	if (http_rc != 0 || !body) {
		/* The policy/auth source is unreachable, which is a transport
		 * availability failure, not a credential decision. Mosquitto maps
		 * MOSQ_ERR_SERVER_UNAVAILABLE to CONNACK 0x88 (server unavailable)
		 * instead of 0x87 (not authorized) for MQTT 5 clients, so an operator
		 * does not misread a policy outage as revoked credentials. */
		result->rc = MOSQ_ERR_SERVER_UNAVAILABLE;
		snprintf(result->error, sizeof(result->error), "auth service unavailable");
		return result;
	}
	copy = dup_string(body);
	if (!copy) {
		result_free(result);
		return NULL;
	}
	for (line = strtok_r(copy, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
		size_t len = strlen(line);

		if (len && line[len - 1] == '\r') {
			line[len - 1] = '\0';
		}
		if (first) {
			first = false;
			if (strcmp(line, "whalerein/1") == 0) {
				continue;
			}
		}
		if (strcmp(line, "ok") == 0) {
			ok = true;
		} else if (strncmp(line, "deny", 4) == 0) {
			result->rc = MOSQ_ERR_AUTH;
			snprintf(result->error, sizeof(result->error), "%.*s",
				 (int)strcspn(line + 4, " "), line + 4);
			/* Preserve retryable policy failure as server unavailable.
			 * The broker build also preserves it for deferred CONNECT. */
			if (line[4] == ' ' && strcmp(line + 5, "unavailable") == 0) {
				result->rc = MOSQ_ERR_SERVER_UNAVAILABLE;
			}
		} else if (strncmp(line, "kind ", 5) == 0) {
			const char *value = line + 5;

			if (strcmp(value, "host") == 0) {
				result->kind = KIND_HOST;
			} else if (strcmp(value, "device") == 0) {
				result->kind = KIND_DEVICE;
			} else if (strcmp(value, "probe") == 0) {
				result->kind = KIND_PROBE;
			} else if (strcmp(value, "access") == 0) {
				result->kind = KIND_ACCESS;
			}
		} else if (strncmp(line, "host ", 5) == 0) {
			safe_free(&result->host_id);
			result->host_id = dup_string(line + 5);
		} else if (strncmp(line, "device ", 7) == 0) {
			safe_free(&result->device_id);
			result->device_id = dup_string(line + 7);
		} else if (strncmp(line, "session ", 8) == 0) {
			unsigned long long revision;
			long long deadline;

			if (sscanf(line + 8, "%96s %llu %lld", result->session_id, &revision, &deadline) == 3) {
				result->session_revision = revision;
				result->session_deadline_ms = deadline;
			}
		} else if (strncmp(line, "revision ", 9) == 0) {
			result->revision = strtoull(line + 9, NULL, 10);
		} else if (strncmp(line, "ready ", 6) == 0) {
			result->ready = strcmp(line + 6, "1") == 0;
		} else if (strncmp(line, "will ", 5) == 0) {
			result->will_allowed = true;
			safe_free(&result->will_topic);
			result->will_topic = dup_string(line + 5);
		} else if (strncmp(line, "acl ", 4) == 0) {
			const char *rest = line + 4;
			const char *space = strchr(rest, ' ');
			const char *generation_text;
			const char *scope;
			const char *filter;
			char *end = NULL;
			unsigned long long generation;
			int access = 0;

			if (!space || result->acl_count >= MAX_ACL) {
				continue;
			}
			if ((size_t)(space - rest) == 5 && strncmp(rest, "write", 5) == 0) {
				access = ACL_WRITE;
			} else if ((size_t)(space - rest) == 4 && strncmp(rest, "read", 4) == 0) {
				access = ACL_READ;
			} else if ((size_t)(space - rest) == 9 && strncmp(rest, "subscribe", 9) == 0) {
				access = ACL_SUBSCRIBE;
			} else {
				continue;
			}
			generation_text = space + 1;
			scope = strchr(generation_text, ' ');
			if (!scope) {
				continue;
			}
			errno = 0;
			generation = strtoull(generation_text, &end, 10);
			if (errno || end != scope) {
				continue;
			}
			scope++;
			filter = strchr(scope, ' ');
			if (!filter) {
				continue;
			}
			result->acls[result->acl_count].access = access;
			result->acls[result->acl_count].generation = generation;
			result->acls[result->acl_count].host_id =
				(strncmp(scope, "- ", 2) == 0) ? NULL : strndup(scope, (size_t)(filter - scope));
			result->acls[result->acl_count].filter = dup_string(filter + 1);
			if (result->acls[result->acl_count].filter) {
				result->acl_count++;
			} else {
				safe_free(&result->acls[result->acl_count].host_id);
			}
		}
	}
	free(copy);
	if (!ok) {
		if (result->rc != MOSQ_ERR_SERVER_UNAVAILABLE) {
			result->rc = MOSQ_ERR_AUTH;
		}
		if (result->error[0] == '\0') {
			snprintf(result->error, sizeof(result->error), "denied by access");
		}
		return result;
	}
	result->rc = MOSQ_ERR_SUCCESS;
	return result;
}

static struct auth_result *auth_worker(struct auth_job *job, struct auth_buffers *buffers)
{
	size_t used = 0;
	char *body = buffers->body;
	const size_t capacity = sizeof(buffers->body);
	int rc;

	if (!form_append(body, capacity, &used, "clientid", job->client_id) ||
	    !form_append(body, capacity, &used, "username", job->username) ||
	    !form_append(body, capacity, &used, "password", job->password) ||
	    (job->will_topic && !form_append(body, capacity, &used, "will", job->will_topic))) {
		struct auth_result *result = result_parse(job->client_id, NULL, -1);

		if (result) {
			result->rc = MOSQ_ERR_AUTH;
			strcpy(result->error, "authentication request exceeds limit");
		}
		return result;
	}
	rc = http_post(cfg.auth_url, cfg.auth_token, body, buffers, sock_timeout_ms);
	if (rc != 0) {
		mosquitto_log_printf(MOSQ_LOG_WARNING, "whalerein: authentication request failed for %s/%s",
				     job->client_id, job->username);
	}
	return result_parse(job->client_id, rc == 0 ? buffers->response : NULL, rc);
}

static void *worker_main(void *arg)
{
	struct auth_buffers *buffers = arg;

	for (;;) {
		struct auth_job *job;
		struct auth_result *result;

		pthread_mutex_lock(&lock);
		while (!jobs_head && !stopping) {
			pthread_cond_wait(&jobs_cond, &lock);
		}
		if (stopping) {
			pthread_mutex_unlock(&lock);
			break;
		}
		job = jobs_head;
		jobs_head = job->next;
		if (!jobs_head) {
			jobs_tail = NULL;
		}
		pthread_mutex_unlock(&lock);

		result = auth_worker(job, buffers);
		pthread_mutex_lock(&lock);
		if (result) {
			result->username = job->username;
			job->username = NULL;
			result->queued_ms = now_ms();
			result->auth_order = job->auth_order;
			result->next = completed;
			completed = result;
		}
		pthread_mutex_unlock(&lock);

		safe_free(&job->client_id);
		safe_free(&job->username);
		safe_free(&job->password);
		safe_free(&job->will_topic);
		free(job);
	}
	free(buffers);
	return NULL;
}

static void stop_workers(void)
{
	if (workers_started) {
		int i;

		pthread_mutex_lock(&lock);
		stopping = true;
		pthread_cond_broadcast(&jobs_cond);
		pthread_mutex_unlock(&lock);
		for (i = 0; i < workers_started; i++) {
			pthread_join(worker_ids[i], NULL);
		}
		workers_started = 0;
	}
}

/* ------------------------------------------------------------------ */
/* plugin callbacks                                                   */
/* ------------------------------------------------------------------ */

static enum principal_kind kind_from_username(const char *username)
{
	if (!username) {
		return KIND_NONE;
	}
	if (strncmp(username, "host:", 5) == 0) {
		return KIND_HOST;
	}
	if (strncmp(username, "device:", 7) == 0 || strncmp(username, "session:", 8) == 0) {
		return KIND_DEVICE;
	}
	if (strncmp(username, "probe:", 6) == 0) {
		return KIND_PROBE;
	}
	return KIND_NONE;
}

static const struct {
	int access;
	const char *filter;
} access_acls[] = {
	{ACL_WRITE, "whalerein/v1/h/+/request"},
	{ACL_WRITE, "whalerein/v1/h/+/svc/self-status/request"},
	{ACL_WRITE, "whalerein/v1/h/+/d/+/event"},
	{ACL_WRITE, "whalerein/v1/h/+/d/+/notice"},
	{ACL_WRITE, "whalerein/v1/h/+/d/+/reply"},
	{ACL_WRITE, "whalerein/v1/h/+/presence"},
	{ACL_WRITE, "$CONTROL/whalerein/v1"},
	{ACL_READ, "whalerein/v1/h/+/result"},
	{ACL_READ, "whalerein/v1/h/+/svc/self-status/reply"},
	{ACL_READ, "whalerein/v1/h/+/event"},
	{ACL_READ, "whalerein/v1/h/+/d/+/query"},
	{ACL_READ, "whalerein/v1/h/+/d/+/ready"},
	{ACL_READ, "whalerein/v1/control/reply"},
	{ACL_READ, "whalerein/v1/control/events"},
};

static int basic_auth_callback(int event, void *event_data, void *userdata)
{
	struct mosquitto_evt_basic_auth *ed = event_data;
	const char *client_id;
	const char *username;
	const char *password;
	struct auth_job *job;
	enum principal_kind local_kind;

	UNUSED(event);
	UNUSED(userdata);

	if (!ed || !ed->client) {
		return MOSQ_ERR_AUTH;
	}
	client_id = mosquitto_client_id(ed->client);
	username = mosquitto_client_username(ed->client);
	password = ed->password;
	if (!client_id || !username) {
		return MOSQ_ERR_AUTH;
	}

	/* The internal Access identity authenticates locally so startup and
	 * recovery never depend on the Access HTTP listener. */
	if (cfg.access_username && strcmp(username, cfg.access_username) == 0) {
		struct auth_result *result;
		size_t i;

		if (!cfg.access_password || !password || strcmp(password, cfg.access_password) != 0) {
			return MOSQ_ERR_AUTH;
		}
		result = calloc(1, sizeof(*result));
		if (!result) {
			return MOSQ_ERR_NOMEM;
		}
		result->client_id = dup_string(client_id);
		result->username = dup_string(username);
		result->kind = KIND_ACCESS;
		result->rc = MOSQ_ERR_SUCCESS;
		result->ready = true;
		result->queued_ms = now_ms();
		result->acls = calloc(sizeof(access_acls) / sizeof(access_acls[0]), sizeof(*result->acls));
		if (!result->acls || !result->client_id || !result->username) {
			result_free(result);
			return MOSQ_ERR_NOMEM;
		}
		for (i = 0; i < sizeof(access_acls) / sizeof(access_acls[0]); i++) {
			result->acls[i].access = access_acls[i].access;
			result->acls[i].filter = dup_string(access_acls[i].filter);
			if (!result->acls[i].filter) {
				result_free(result);
				return MOSQ_ERR_NOMEM;
			}
			result->acl_count++;
		}
		pthread_mutex_lock(&lock);
		result->next = completed;
		completed = result;
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_AUTH_DELAYED;
	}

	local_kind = kind_from_username(username);
	if (local_kind == KIND_NONE) {
		return MOSQ_ERR_AUTH;
	}
	{
		const char *principal_id = strchr(username, ':');
		enum principal_kind block_kind = local_kind;
		bool blocked;
		bool stale;

		principal_id = principal_id ? principal_id + 1 : "";
		/* A managed session has no Device id in its username. Access pushes
		 * the session's own principal so the synchronous gate can deny it;
		 * deferred auth would answer 0x87 and clients would treat that as a
		 * rejected credential. */
		if (strncmp(username, "session:", 8) == 0) {
			block_kind = KIND_SESSION;
		}
		pthread_mutex_lock(&lock);
		blocked = blocked_principal_active_locked(block_kind, principal_id);
		stale = !policy_fresh_locked();
		pthread_mutex_unlock(&lock);
		if (blocked) {
			/* A quota block is not a credential decision. Server-busy maps
			 * to CONNACK 0x89 here because the synchronous callback keeps
			 * the reason; deferred auth would answer 0x87. */
			mosquitto_log_printf(MOSQ_LOG_WARNING,
					     "whalerein: external CONNECT refused for a blocked principal");
			return MOSQ_ERR_SERVER_BUSY;
		}
		if (stale) {
			/* Access has not confirmed policy within the validity window.
			 * Fail closed and report server-unavailable rather than
			 * not-authorized so the client does not misread this as revoked
			 * credentials. */
			mosquitto_log_printf(MOSQ_LOG_WARNING,
					     "whalerein: external CONNECT refused while policy is stale");
			return MOSQ_ERR_SERVER_UNAVAILABLE;
		}
	}
	job = calloc(1, sizeof(*job));
	if (!job) {
		return MOSQ_ERR_NOMEM;
	}
	job->client_id = dup_string(client_id);
	job->username = dup_string(username);
	job->password = dup_string(password ? password : "");
	if (!job->client_id || !job->username || !job->password) {
		safe_free(&job->client_id);
		safe_free(&job->username);
		safe_free(&job->password);
		free(job);
		return MOSQ_ERR_NOMEM;
	}
	pthread_mutex_lock(&lock);
	if (inflight >= MAX_INFLIGHT) {
		pthread_mutex_unlock(&lock);
		safe_free(&job->client_id);
		safe_free(&job->username);
		safe_free(&job->password);
		free(job);
		mosquitto_log_printf(MOSQ_LOG_WARNING, "whalerein: auth queue full");
		return MOSQ_ERR_AUTH;
	}
	inflight++;
	job->auth_order = ++auth_order;
	job->next = NULL;
	if (jobs_tail) {
		jobs_tail->next = job;
	} else {
		jobs_head = job;
	}
	jobs_tail = job;
	pthread_cond_signal(&jobs_cond);
	pthread_mutex_unlock(&lock);
	return MOSQ_ERR_AUTH_DELAYED;
}

static void install_policy_locked(struct wclient *client, struct auth_result *result)
{
	size_t i;

	client->kind = result->kind;
	snprintf(client->session_id, sizeof(client->session_id), "%s", result->session_id);
	client->session_revision = result->session_revision;
	client->session_deadline_ms = result->session_deadline_ms;
	safe_free(&client->host_id);
	safe_free(&client->device_id);
	client->host_id = dup_string(result->host_id);
	client->device_id = dup_string(result->device_id);
	client_clear_acls(client);
	for (i = 0; i < result->acl_count; i++) {
		if (!acl_still_valid_locked(client, &result->acls[i])) {
			clear_parsed_acls(&result->acls[i], 1);
			continue;
		}
		result->acls[client->acl_count++] = result->acls[i];
	}
	if (client->acl_count > 0) {
		client->acls = realloc(result->acls, client->acl_count * sizeof(*result->acls));
		if (!client->acls) {
			client->acls = result->acls;
		}
		result->acls = NULL;
	}
	result->acl_count = 0;
	client->revision = result->revision;
	client->managed_policy_until_ms = client->session_id[0] ? now_ms() + cfg.ttl_ms : 0;
	if (result->revision > applied_revision) {
		applied_revision = result->revision;
	}
}

static int connect_callback(int event, void *event_data, void *userdata)
{
	struct mosquitto_evt_connect *ed = event_data;
	struct auth_result *result = NULL;
	struct auth_result **link;
	const char *client_id;
	struct wclient *client;
	uint64_t seq;

	UNUSED(event);
	UNUSED(userdata);

	if (!ed || !ed->client) {
		return MOSQ_ERR_SUCCESS;
	}
	client_id = mosquitto_client_id(ed->client);
	if (!client_id) {
		return MOSQ_ERR_SUCCESS;
	}
	pthread_mutex_lock(&lock);
	for (link = &completed; *link; link = &(*link)->next) {
		if ((*link)->completed_auth && strcmp((*link)->client_id, client_id) == 0) {
			result = *link;
			*link = result->next;
			break;
		}
	}
	if (!result) {
		mosquitto_log_printf(MOSQ_LOG_DEBUG, "whalerein: connect without completed auth for %s", client_id);
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_SUCCESS;
	}
	client = client_find_locked(client_id);
	if (!client) {
		client = calloc(1, sizeof(*client));
		if (!client) {
			pthread_mutex_unlock(&lock);
			result_free(result);
			return MOSQ_ERR_NOMEM;
		}
		client->client_id = dup_string(client_id);
		if (!client->client_id) {
			free(client);
			pthread_mutex_unlock(&lock);
			result_free(result);
			return MOSQ_ERR_NOMEM;
		}
		client_add_locked(client);
	}
	safe_free(&client->username);
	client->username = dup_string(result->username ? result->username : mosquitto_client_username(ed->client));
	/* Report the superseded connection's remaining bytes before its counters
	 * are re-bound to the new connection reference. */
	if (client->usage_in != client->usage_reported_in ||
	    client->usage_out != client->usage_reported_out) {
		flush_usage_locked(now_ms());
	}
	client->handle = ed->client;
	managed_remove_locked(client);
	client->conn_id = next_conn_id++;
	client->usage_in = 0;
	client->usage_out = 0;
	client->usage_reported_in = 0;
	client->usage_reported_out = 0;
	client->usage_sequence = 0;
	if (client->registry_id == 0) {
		client->registry_id = client->conn_id;
	}
	client->policy_sequence = 0;
	client->seq = next_seq++;
	client->connected = true;
	client->connected_at_ms = now_ms();
	install_policy_locked(client, result);
	if (client->session_id[0]) {
		managed_add_locked(client);
	}
	seq = client->seq;
	publish_event_locked(seq, "connected", client, client->client_id,
			     client->kind == KIND_HOST ? "host" :
			     client->session_id[0] ? "session" :
			     client->kind == KIND_DEVICE ? "device" :
			     client->kind == KIND_PROBE ? "probe" : "access",
			     client->host_id, client->device_id, client->conn_id, 0);
	pthread_mutex_unlock(&lock);
	result_free(result);
	return MOSQ_ERR_SUCCESS;
}

static int disconnect_callback(int event, void *event_data, void *userdata)
{
	struct mosquitto_evt_disconnect *ed = event_data;
	const char *client_id;
	struct wclient *client;
	uint64_t seq;
	char kind[16];

	UNUSED(event);
	UNUSED(userdata);

	if (!ed || !ed->client) {
		return MOSQ_ERR_SUCCESS;
	}
	client_id = mosquitto_client_id(ed->client);
	if (!client_id) {
		return MOSQ_ERR_SUCCESS;
	}
	pthread_mutex_lock(&lock);
	client = client_find_locked(client_id);
	if (!client || !client->connected) {
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_SUCCESS;
	}
	/* A client id can be reconnected before the previous connection's
	 * disconnect callback runs. Only the current connection may change
	 * presence; the superseded one is already accounted for. */
	if (client->handle != ed->client) {
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_SUCCESS;
	}
	if (client->usage_in != client->usage_reported_in ||
	    client->usage_out != client->usage_reported_out) {
		/* A disconnect must not lose the final counters; flush under the same
		 * policy lock, before the connection is marked absent. */
		flush_usage_locked(now_ms());
	}
	managed_remove_locked(client);
	client->connected = false;
	client->seq = next_seq++;
	seq = client->seq;
	snprintf(kind, sizeof(kind), "%s",
		 client->kind == KIND_HOST ? "host" :
		 client->session_id[0] ? "session" :
		 client->kind == KIND_DEVICE ? "device" :
		 client->kind == KIND_PROBE ? "probe" : "access");
	publish_event_locked(seq, "disconnected", client, client_id, kind,
			     client->host_id, client->device_id, client->conn_id, ed->reason);
	pthread_mutex_unlock(&lock);
	return MOSQ_ERR_SUCCESS;
}

static int acl_check_callback(int event, void *event_data, void *userdata)
{
	struct mosquitto_evt_acl_check *ed = event_data;

	const char *client_id;
	const char *username;
	struct wclient *client;
	int access;
	int rc;

	UNUSED(event);
	UNUSED(userdata);

	if (!ed || !ed->client || !ed->topic) {
		return MOSQ_ERR_ACL_DENIED;
	}
	client_id = mosquitto_client_id(ed->client);
	username = mosquitto_client_username(ed->client);
	if (!client_id) {
		return MOSQ_ERR_ACL_DENIED;
	}
	switch (ed->access) {
	case MOSQ_ACL_WRITE:
		access = ACL_WRITE;
		break;
	case MOSQ_ACL_READ:
		access = ACL_READ;
		break;
	case MOSQ_ACL_SUBSCRIBE:
		access = ACL_SUBSCRIBE;
		break;
	case MOSQ_ACL_UNSUBSCRIBE:
		return MOSQ_ERR_SUCCESS;
	default:
		return MOSQ_ERR_ACL_DENIED;
	}
	pthread_mutex_lock(&lock);
	client = client_find_locked(client_id);
	if (!client && username && cfg.access_username && strcmp(username, cfg.access_username) == 0) {
		/* Access identity policy is fixed and does not need CONNECT state. */

		size_t i;

		rc = MOSQ_ERR_ACL_DENIED;
		for (i = 0; i < sizeof(access_acls) / sizeof(access_acls[0]); i++) {
			int wanted = access == ACL_SUBSCRIBE ? (ACL_SUBSCRIBE | ACL_READ) : access;

			if (!(access_acls[i].access & wanted)) {
				continue;
			}
			if (access == ACL_SUBSCRIBE ? filter_covers(access_acls[i].filter, ed->topic)
			    : topic_matches(access_acls[i].filter, ed->topic)) {
				rc = MOSQ_ERR_SUCCESS;
				break;
			}
		}
		pthread_mutex_unlock(&lock);
		return rc;
	}
	rc = acl_decide_locked(client, access, ed->topic);
	pthread_mutex_unlock(&lock);
	return rc;
}

/* Stamp the authenticated ingress connection. External principals cannot set
 * the reserved connection reference or delivery target themselves. */
static int message_in_callback(int event, void *event_data, void *userdata)
{
	struct mosquitto_evt_message *ed = event_data;
	struct wclient *client;
	const char *client_id;
	char ref[CONN_REF_LEN];
	int rc = MOSQ_ERR_SUCCESS;

	UNUSED(event);
	UNUSED(userdata);

	if (!ed || !ed->client || !ed->topic) {
		return MOSQ_ERR_SUCCESS;
	}
	client_id = mosquitto_client_id(ed->client);
	if (!client_id) {
		return MOSQ_ERR_ACL_DENIED;
	}
	pthread_mutex_lock(&lock);
	client = client_find_locked(client_id);
	if (!client || !client->connected || client->handle != ed->client) {
		mosquitto_log_printf(MOSQ_LOG_WARNING, "whalerein: message-in unknown client %s", client_id);
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_ACL_DENIED;
	}
	if (client->kind != KIND_ACCESS &&
	    (user_property_present(ed->properties, PROP_CONNECTION) ||
	     user_property_present(ed->properties, PROP_TARGET) ||
	     user_property_present(ed->properties, PROP_MANAGED_ORIGIN))) {
		mosquitto_log_printf(MOSQ_LOG_WARNING, "whalerein: message-in reserved property from %s", client_id);
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_ACL_DENIED;
	}
	/* Relay topics carry one live message. A retained PUBLISH would make the
	 * broker replay a query/result/event to a future subscriber and outlive
	 * the connection that sent it, so it is never part of the contract. */
	if (ed->retain) {
		mosquitto_log_printf(MOSQ_LOG_WARNING, "whalerein: retained relay publish from %s", client_id);
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_ACL_DENIED;
	}
	/* Count topic plus payload bytes after every admission check passed. */
	if (client->kind == KIND_HOST || client->kind == KIND_DEVICE) {
		meter_add(&client->usage_in, strlen(ed->topic), ed->payloadlen);
	}
	connection_ref(client, ref, sizeof(ref));
	if (mosquitto_property_add_string_pair(&ed->properties, MQTT_PROP_USER_PROPERTY,
					       PROP_CONNECTION, ref) != MOSQ_ERR_SUCCESS) {
		rc = MOSQ_ERR_NOMEM;
	} else if (client->session_id[0] &&
		   mosquitto_property_add_string_pair(&ed->properties, MQTT_PROP_USER_PROPERTY,
						     PROP_MANAGED_ORIGIN, ref) != MOSQ_ERR_SUCCESS) {
		rc = MOSQ_ERR_NOMEM;
	}
	pthread_mutex_unlock(&lock);
	return rc;
}

/* Revalidate the original managed publisher after broker queueing. */
static bool managed_origin_allowed_locked(const mosquitto_property *properties, const char *topic)
{
	char ref[CONN_REF_LEN];
	struct wclient *source;

	if (!user_property_value(properties, PROP_MANAGED_ORIGIN, ref, sizeof(ref))) {
		return true;
	}
	if (strlen(ref) <= EPOCH_LEN + 1 || ref[EPOCH_LEN] != ':') {
		return false;
	}
	source = managed_find_locked(strtoull(ref + EPOCH_LEN + 1, NULL, 10));
	return source && source->connected && same_connection(source, ref) &&
	       acl_decide_locked(source, ACL_WRITE, topic) == MOSQ_ERR_SUCCESS;
}

/* Re-check the receiving connection and its current policy at the final
 * delivery seam so a queued packet cannot outlive a grant, replacement or
 * broker-epoch change. */
static int message_out_callback(int event, void *event_data, void *userdata)
{
	struct mosquitto_evt_message *ed = event_data;
	struct wclient *client;
	const char *client_id;
	char expected[CONN_REF_LEN];
	char target[CONN_REF_LEN];

	UNUSED(event);
	UNUSED(userdata);

	if (!ed || !ed->client || !ed->topic) {
		return MOSQ_ERR_ACL_DENIED;
	}
	client_id = mosquitto_client_id(ed->client);
	if (!client_id) {
		return MOSQ_ERR_ACL_DENIED;
	}
	pthread_mutex_lock(&lock);
	client = client_find_locked(client_id);
	if (!client || !client->connected || client->handle != ed->client) {
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_ACL_DENIED;
	}
	if (acl_decide_locked(client, ACL_READ, ed->topic) != MOSQ_ERR_SUCCESS ||
	    !managed_origin_allowed_locked(ed->properties, ed->topic)) {
		pthread_mutex_unlock(&lock);
		return MOSQ_ERR_ACL_DENIED;
	}
	if (directed_topic(ed->topic)) {
		connection_ref(client, expected, sizeof(expected));
		if (!user_property_value(ed->properties, PROP_TARGET, target, sizeof(target)) ||
		    strcmp(target, expected) != 0) {
			pthread_mutex_unlock(&lock);
			return MOSQ_ERR_ACL_DENIED;
		}
	}
	/* Count a delivery only after the connection, policy and target fences
	 * all passed. */
	if (client->kind == KIND_HOST || client->kind == KIND_DEVICE) {
		meter_add(&client->usage_out, strlen(ed->topic), ed->payloadlen);
	}
	pthread_mutex_unlock(&lock);
	return MOSQ_ERR_SUCCESS;
}

static int control_callback(int event, void *event_data, void *userdata)
{
	UNUSED(event);
	UNUSED(userdata);
	handle_control(event_data);
	return MOSQ_ERR_SUCCESS;
}

static void close_expired_session_clients(int64_t now)
{
	char clients_to_close[256][256];
	size_t count = 0;
	size_t index;
	struct wclient *client;
	struct session_fence **link;
	struct session_fence *fence;

	pthread_mutex_lock(&lock);
	for (link = &session_fences; (fence = *link) != NULL;) {
		if (fence->retained_until_ms <= now) {
			*link = fence->next;
			free(fence);
		} else {
			link = &fence->next;
		}
	}
	for (client = clients; client && count < 256; client = client->next) {
		if (client->connected && client->session_id[0] &&
		    (client->managed_policy_until_ms <= now ||
		     !session_valid_locked(client->session_id, client->session_deadline_ms))) {
			snprintf(clients_to_close[count++], sizeof(clients_to_close[0]), "%s", client->client_id);
		}
	}
	pthread_mutex_unlock(&lock);
	for (index = 0; index < count; index++) {
		mosquitto_kick_client_by_clientid(clients_to_close[index], false);
	}
}

static int tick_callback(int event, void *event_data, void *userdata)
{
	struct mosquitto_evt_tick *ed = event_data;
	struct auth_result *result;
	struct wclient *client;
	struct wclient **link;
	time_t now;
	static int64_t next_session_scan_ms;
	static int64_t next_usage_scan_ms;

	UNUSED(event);
	UNUSED(userdata);

	now = now_ms();
	if (now >= next_usage_scan_ms) {
		pthread_mutex_lock(&lock);
		blocked_principals_purge_locked(now);
		flush_usage_locked(now);
		next_usage_scan_ms = now + USAGE_FLUSH_INTERVAL_MS;
		pthread_mutex_unlock(&lock);
	}
	if (now >= next_session_scan_ms) {
		close_expired_session_clients(now);
		next_session_scan_ms = now + SESSION_SCAN_INTERVAL_MS;
	}
	{
		struct {
			char client_id[256];
			int rc;
		} batch[256];
		size_t batch_count = 0;
		size_t i;

		pthread_mutex_lock(&lock);
		for (result = completed; result && batch_count < 256; result = result->next) {
			int rc = result->rc;

			if (result->completed_auth) {
				continue;
			}
			struct session_fence *fence = result->session_id[0] ?
				session_fence_locked(result->session_id) : NULL;
			if (rc == MOSQ_ERR_SUCCESS && result->kind != KIND_ACCESS &&
			    (!policy_fresh_locked() ||
			     (fence && !fence->terminal && result->auth_order <= fence->auth_through))) {
				rc = MOSQ_ERR_SERVER_UNAVAILABLE;
			}
			if (rc == MOSQ_ERR_SUCCESS && (!result->ready || result->kind == KIND_NONE ||
			    !session_valid_locked(result->session_id, result->session_deadline_ms) ||
			    (result->username && strncmp(result->username, "session:", 8) == 0 &&
			     strcmp(result->session_id, result->username + 8) != 0))) {
				rc = MOSQ_ERR_AUTH;
			}
			if (inflight > 0) {
				inflight--;
			}
			result->completed_auth = true;
			snprintf(batch[batch_count].client_id, sizeof(batch[batch_count].client_id), "%s", result->client_id);
			batch[batch_count].rc = rc;
			batch_count++;
		}
		pthread_mutex_unlock(&lock);

		/* Completion runs the CONNECT callback synchronously, so it must not
		 * hold the plugin lock. The result stays in the list until that
		 * callback consumes it. */
		for (i = 0; i < batch_count; i++) {
			mosquitto_log_printf(MOSQ_LOG_DEBUG, "whalerein: completing auth for %s rc=%d",
					     batch[i].client_id, batch[i].rc);
			mosquitto_complete_basic_auth(batch[i].client_id, batch[i].rc);
		}
	}

	pthread_mutex_lock(&lock);
	/* Drop completions that never produced a CONNECT event. */
	{
		struct auth_result **result_link = &completed;

		while ((result = *result_link) != NULL) {
			if (result->completed_auth && now - result->queued_ms > 30000) {
				*result_link = result->next;
				result_free(result);
				continue;
			}
			result_link = &result->next;
		}
	}
	link = &clients;
	while ((client = *link) != NULL) {
		if (!client->connected && client->kind != KIND_ACCESS &&
		    now - client->connected_at_ms > WILL_GRACE_MS) {
			client_remove_locked(link);
			continue;
		}
		link = &client->next;
	}
	if (ed) {
		ed->next_ms = 5;
	}
	pthread_mutex_unlock(&lock);
	return MOSQ_ERR_SUCCESS;
}

/* ------------------------------------------------------------------ */
/* plugin lifecycle                                                   */
/* ------------------------------------------------------------------ */

static char *read_secret_file(const char *path)
{
	FILE *file;
	char buffer[1024];
	size_t len;

	if (!path) {
		return NULL;
	}
	file = fopen(path, "r");
	if (!file) {
		mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: cannot open %s", path);
		return NULL;
	}
	if (!fgets(buffer, sizeof(buffer), file)) {
		fclose(file);
		return NULL;
	}
	fclose(file);
	len = strlen(buffer);
	while (len > 0 && (buffer[len - 1] == '\n' || buffer[len - 1] == '\r')) {
		buffer[--len] = '\0';
	}
	if (len == 0) {
		return NULL;
	}
	return dup_string(buffer);
}

static bool option_value(struct mosquitto_opt *opts, int count, const char *key, char **out)
{
	int i;

	for (i = 0; i < count; i++) {
		if (strcmp(opts[i].key, key) == 0) {
			*out = dup_string(opts[i].value);
			return *out != NULL;
		}
	}
	return false;
}

int mosquitto_plugin_init(mosquitto_plugin_id_t *identifier, void **user_data,
			  struct mosquitto_opt *opts, int opt_count)
{
	char *value = NULL;
	int rc;
	int i;

	UNUSED(user_data);

	mosq_pid = identifier;
	mosquitto_plugin_set_info(identifier, PLUGIN_NAME, PLUGIN_VERSION);

	memset(&cfg, 0, sizeof(cfg));
	cfg.timeout_ms = DEFAULT_TIMEOUT_MS;
	cfg.workers = DEFAULT_WORKERS;
	cfg.ttl_ms = DEFAULT_TTL_MS;
	if (!option_value(opts, opt_count, "access_username", &cfg.access_username)) {
		cfg.access_username = dup_string("access");
	}
	if (!option_value(opts, opt_count, "access_password_file", &value)) {
		mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: access_password_file is required");
		return MOSQ_ERR_INVAL;
	}
	cfg.access_password = read_secret_file(value);
	safe_free(&value);
	if (!cfg.access_password) {
		return MOSQ_ERR_INVAL;
	}
	if (!option_value(opts, opt_count, "access_auth_url", &cfg.auth_url)) {
		mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: access_auth_url is required");
		return MOSQ_ERR_INVAL;
	}
	if (option_value(opts, opt_count, "access_auth_token_file", &value)) {
		cfg.auth_token = read_secret_file(value);
		safe_free(&value);
		if (!cfg.auth_token) {
			return MOSQ_ERR_INVAL;
		}
	}
	if (option_value(opts, opt_count, "auth_timeout_ms", &value)) {
		cfg.timeout_ms = atoi(value);
		safe_free(&value);
	}
	if (option_value(opts, opt_count, "auth_workers", &value)) {
		cfg.workers = atoi(value);
		safe_free(&value);
	}
	if (option_value(opts, opt_count, "policy_ttl_ms", &value)) {
		cfg.ttl_ms = atoi(value);
		safe_free(&value);
	}
	if (cfg.timeout_ms < 50 || cfg.timeout_ms > 10000) {
		mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: auth_timeout_ms out of range");
		return MOSQ_ERR_INVAL;
	}
	if (cfg.workers < 1 || cfg.workers > DEFAULT_WORKERS) {
		cfg.workers = DEFAULT_WORKERS;
	}
	if (cfg.ttl_ms < 1000 || cfg.ttl_ms > MAX_TTL_MS) {
		mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: policy_ttl_ms out of range");
		return MOSQ_ERR_INVAL;
	}
	sock_timeout_ms = cfg.timeout_ms;
	policy_fresh_until_ms = 0;
	generate_broker_epoch();

	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_BASIC_AUTH, basic_auth_callback, NULL, NULL);
	if (rc) {
		return rc;
	}
	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_ACL_CHECK, acl_check_callback, NULL, NULL);
	if (rc) {
		return rc;
	}
	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_CONNECT, connect_callback, NULL, NULL);
	if (rc) {
		return rc;
	}
	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_DISCONNECT, disconnect_callback, NULL, NULL);
	if (rc) {
		return rc;
	}
	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_TICK, tick_callback, NULL, NULL);
	if (rc) {
		return rc;
	}
	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_MESSAGE_IN, message_in_callback,
					 NULL, NULL);
	if (rc) {
		return rc;
	}
	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_MESSAGE_OUT, message_out_callback,
					 NULL, NULL);
	if (rc) {
		return rc;
	}
	rc = mosquitto_callback_register(mosq_pid, MOSQ_EVT_CONTROL, control_callback,
					 CONTROL_SUBSCRIBE_TOPIC, NULL);
	if (rc) {
		return rc;
	}

	stopping = false;
	for (i = 0; i < cfg.workers; i++) {
		struct auth_buffers *buffers = malloc(sizeof(*buffers));

		if (!buffers || pthread_create(&worker_ids[i], NULL, worker_main, buffers) != 0) {
			free(buffers);
			stop_workers();
			mosquitto_log_printf(MOSQ_LOG_ERR, "whalerein: cannot start auth worker");
			return MOSQ_ERR_UNKNOWN;
		}
		workers_started++;
	}
	return MOSQ_ERR_SUCCESS;
}

int mosquitto_plugin_cleanup(void *user_data, struct mosquitto_opt *opts, int opt_count)
{
	UNUSED(user_data);
	UNUSED(opts);
	UNUSED(opt_count);

	stop_workers();
	pthread_mutex_lock(&lock);
	while (jobs_head) {
		struct auth_job *job = jobs_head;

		jobs_head = job->next;
		safe_free(&job->client_id);
		safe_free(&job->username);
		safe_free(&job->password);
		safe_free(&job->will_topic);
		free(job);
	}
	while (completed) {
		struct auth_result *result = completed;

		completed = result->next;
		result_free(result);
	}
	while (fences) {
		struct fence *fence = fences;

		fences = fence->next;
		safe_free(&fence->device_id);
		safe_free(&fence->host_id);
		free(fence);
	}
	while (session_fences) {
		struct session_fence *fence = session_fences;

		session_fences = fence->next;
		free(fence);
	}
	blocked_principals_free_all_locked();
	clients_free_all_locked();
	pthread_mutex_unlock(&lock);

	safe_free(&cfg.access_username);
	safe_free(&cfg.access_password);
	safe_free(&cfg.auth_url);
	safe_free(&cfg.auth_token);
	return MOSQ_ERR_SUCCESS;
}
