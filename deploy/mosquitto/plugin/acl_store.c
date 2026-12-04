#include "acl_store.h"

#include <string.h>

#define CLIENT_BUCKETS 4096

struct wclient *clients;
static struct wclient *client_buckets[CLIENT_BUCKETS];

static size_t client_bucket(const char *client_id)
{
	const unsigned char *p = (const unsigned char *)client_id;
	uint32_t hash = UINT32_C(2166136261);

	for (; *p; p++) {
		hash = (hash ^ *p) * UINT32_C(16777619);
	}
	return hash % CLIENT_BUCKETS;
}

struct wclient *client_find_locked(const char *client_id)
{
	struct wclient *client;

	for (client = client_buckets[client_bucket(client_id)]; client; client = client->bucket_next) {
		if (strcmp(client->client_id, client_id) == 0) {
			return client;
		}
	}
	return NULL;
}

void client_add_locked(struct wclient *client)
{
	size_t bucket = client_bucket(client->client_id);

	client->next = clients;
	clients = client;
	client->bucket_next = client_buckets[bucket];
	client_buckets[bucket] = client;
}

void clear_parsed_acls(struct acl_entry *entries, size_t count)
{
	size_t i;

	for (i = 0; i < count; i++) {
		safe_free(&entries[i].filter);
		safe_free(&entries[i].host_id);
	}
}

void client_clear_acls(struct wclient *client)
{
	clear_parsed_acls(client->acls, client->acl_count);
	free(client->acls);
	client->acls = NULL;
	client->acl_count = 0;
}

void client_remove_locked(struct wclient **link)
{
	struct wclient *client = *link;
	struct wclient **bucket_link = &client_buckets[client_bucket(client->client_id)];

	while (*bucket_link != client) {
		bucket_link = &(*bucket_link)->bucket_next;
	}
	*bucket_link = client->bucket_next;
	*link = client->next;
	client_clear_acls(client);
	safe_free(&client->client_id);
	safe_free(&client->username);
	safe_free(&client->host_id);
	safe_free(&client->device_id);
	free(client);
}

void clients_free_all_locked(void)
{
	while (clients) {
		client_remove_locked(&clients);
	}
}
