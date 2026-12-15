// Package blocks enforces Cloud's durable workspace blocks inside Access.
//
// It owns exactly one concern: the blocked-principal set. It applies the
// `workspace_block` sync command to the store, reconciles the durable rows into
// the live WebSocket connection set, pushes that set to connected clients and kicks
// Device connections in a blocked workspace. It never counts usage.
//
// Dependency direction: blocks depends on meter only for the shared meter
// identifiers, and on store/sync ports for durability; meter never imports
// blocks. Accounting lives in package meter, NIC counter IO in package hostnic.
package blocks
