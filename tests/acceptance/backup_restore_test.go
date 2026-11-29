//go:build acceptance

package acceptance

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/base64"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// TestBackupRestoreCannotResurrectGrantOrDuplicateCommand restores a trusted
// backup of the live installation into an isolated copy and applies the
// documented post-restore invalidation. It proves that:
//
//   - an unmodified historical restore really does contain an active old grant
//     and the completed command record (the hazard is real);
//   - after invalidation no grant or credential can authorize the old device;
//   - the completed command deduplication record is preserved, so restoring the
//     backup cannot make the same command execute twice.
//
// The backup itself is produced by the shipped whalerein-access-backup binary
// while Access is stopped, which is the documented quiesced procedure.
func TestBackupRestoreCannotResurrectGrantOrDuplicateCommand(t *testing.T) {
	s := newStack(t)
	commandID := uniqueID("accept-restore-command")
	commandRequest := uniqueID("accept-restore-command-row")
	inFlightRequest := uniqueID("accept-restore-inflight")
	s.withStoppedDatabase(t, func(db *sql.DB) {
		insertRequest(t, db, s.hostID, s.devices[0], commandRequest, commandID, 3, "succeeded", time.Now().Add(time.Hour), "none", []byte("command-body"), []byte("result-body"))
		insertRequest(t, db, s.hostID, s.devices[0], inFlightRequest, "", 3, "host_accepted", time.Now().Add(time.Hour), "published", []byte("in-flight-body"), nil)
	})

	restored := openDatabase(t, createBackup(t, s))
	ctx := context.Background()

	// The hazard: an untouched restore still authorizes the old device and
	// still contains the completed command record.
	var activeGrants, credentials, commands int
	if err := restored.QueryRowContext(ctx, "SELECT count(*) FROM grants WHERE host_id=$1 AND device_id=$2 AND revoked_at IS NULL", s.hostID, s.devices[0]).Scan(&activeGrants); err != nil {
		t.Fatalf("count restored grants: %v", err)
	}
	if activeGrants != 1 {
		t.Fatalf("untouched restore active grants = %d, want 1 (proving the hazard)", activeGrants)
	}
	if err := restored.QueryRowContext(ctx, "SELECT count(*) FROM device_credentials WHERE device_id=$1", s.devices[0]).Scan(&credentials); err != nil {
		t.Fatalf("count restored credentials: %v", err)
	}
	if credentials == 0 {
		t.Fatal("untouched restore lost the old credential; the test would not prove anything")
	}
	if err := restored.QueryRowContext(ctx, "SELECT count(*) FROM requests WHERE command_id=$1", commandID).Scan(&commands); err != nil {
		t.Fatalf("count restored commands: %v", err)
	}
	if commands != 1 {
		t.Fatalf("untouched restore command rows = %d, want 1", commands)
	}

	if _, err := restored.ExecContext(ctx, restoreInvalidationSQL); err != nil {
		t.Fatalf("apply documented restore invalidation: %v", err)
	}

	if err := restored.QueryRowContext(ctx, "SELECT count(*) FROM grants WHERE host_id=$1 AND device_id=$2 AND revoked_at IS NULL", s.hostID, s.devices[0]).Scan(&activeGrants); err != nil {
		t.Fatalf("count invalidated grants: %v", err)
	}
	if activeGrants != 0 {
		t.Fatalf("invalidated restore still has %d active grants", activeGrants)
	}
	if err := restored.QueryRowContext(ctx, "SELECT count(*) FROM device_credentials").Scan(&credentials); err != nil {
		t.Fatalf("count invalidated credentials: %v", err)
	}
	if credentials != 0 {
		t.Fatalf("invalidated restore kept %d device credentials", credentials)
	}
	var pairingOperations int
	if err := restored.QueryRowContext(ctx, "SELECT count(*) FROM pairing_operations").Scan(&pairingOperations); err != nil {
		t.Fatalf("count pairing operations: %v", err)
	}
	if pairingOperations != 0 {
		t.Fatalf("invalidated restore kept %d pairing operations", pairingOperations)
	}
	var status, forwardState string
	if err := restored.QueryRowContext(ctx, "SELECT status, forward_state FROM requests WHERE request_id=$1", inFlightRequest).Scan(&status, &forwardState); err != nil {
		t.Fatalf("read restored in-flight request: %v", err)
	}
	if status != "unknown" || forwardState != "none" {
		t.Fatalf("restored in-flight request = %s/%s, want unknown/none (never falsely settled or forwarded)", status, forwardState)
	}

	// The completed command dedupe record survives invalidation and still
	// rejects a duplicate command id, so a restore cannot re-execute it.
	if err := restored.QueryRowContext(ctx, "SELECT status FROM requests WHERE command_id=$1", commandID).Scan(&status); err != nil {
		t.Fatalf("read restored command: %v", err)
	}
	if status != "succeeded" {
		t.Fatalf("restored command status = %q, want succeeded", status)
	}
	if _, err := restored.ExecContext(ctx, `
		INSERT INTO requests (request_id, host_id, device_id, command_id, kind, status, expires_at)
		VALUES ($1,$2,$3,$4,3,'received',$5)`,
		uniqueID("accept-restore-duplicate"), s.hostID, s.devices[0], commandID, unixMilli(time.Now().Add(time.Hour))); err == nil {
		t.Fatal("restored command record allowed a duplicate command id")
	}
}

// createBackup produces one trusted quiesced backup with the shipped CLI and
// returns its host path. Access is stopped for the snapshot and restarted
// before the case continues.
func createBackup(t *testing.T, s *stack) string {
	t.Helper()
	stop := requireConfig(t, "WHALEREIN_ACCEPTANCE_STOP_ACCESS", s.stopAccess)
	start := requireConfig(t, "WHALEREIN_ACCEPTANCE_START_ACCESS", s.startAccess)
	image := strings.TrimSpace(os.Getenv("WHALEREIN_ACCEPTANCE_ACCESS_IMAGE"))
	if image == "" {
		image = "whalerein-access:local"
	}
	if output, err := exec.Command("docker", "image", "inspect", image).CombinedOutput(); err != nil {
		t.Fatalf("access image %q is required for the backup case: %v (%s)", image, err, output)
	}

	workDir := filepath.Join(repositoryRoot(), ".data", "acceptance", "backup-"+uniqueID("run"))
	if err := os.MkdirAll(workDir, 0o700); err != nil {
		t.Fatalf("create backup directory: %v", err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(workDir) })

	key := make([]byte, 32)
	if _, err := rand.Read(key); err != nil {
		t.Fatalf("generate installation key: %v", err)
	}
	keyPath := filepath.Join(workDir, "installation.key")
	if err := os.WriteFile(keyPath, []byte(base64.StdEncoding.EncodeToString(key)), 0o600); err != nil {
		t.Fatalf("write installation key: %v", err)
	}
	destination := filepath.Join(workDir, "access-backup.db")
	installationID := uniqueID("acceptance-installation")
	dataDir := filepath.Dir(s.databasePath)

	if _, err := runCommand(t, stop); err != nil {
		t.Fatalf("stop Access for backup: %v", err)
	}
	t.Cleanup(func() { runCommandBestEffort(start) })
	uid := strings.TrimSpace(os.Getenv("WHALEREIN_ACCEPTANCE_UID"))
	gid := strings.TrimSpace(os.Getenv("WHALEREIN_ACCEPTANCE_GID"))
	if uid == "" || gid == "" {
		t.Fatal("WHALEREIN_ACCEPTANCE_UID and WHALEREIN_ACCEPTANCE_GID are required to run the backup container as the invoking user")
	}
	output, err := exec.Command("docker", "run", "--rm",
		"--user", uid+":"+gid,
		"--entrypoint", "whalerein-access-backup",
		"-v", dataDir+":/data",
		"-v", workDir+":/backup",
		image,
		"create",
		"--database", "/data/access.db",
		"--out", "/backup/access-backup.db",
		"--installation-id", installationID,
		"--key-file", "/backup/installation.key",
		"--revision", "0",
	).CombinedOutput()
	if err != nil {
		t.Fatalf("create backup: %v (%s)", err, output)
	}
	if _, err := runCommand(t, start); err != nil {
		t.Fatalf("start Access after backup: %v", err)
	}
	waitReady(t, s.accessURL)
	if _, err := os.Stat(destination); err != nil {
		t.Fatalf("backup was not written: %v", err)
	}
	return destination
}
