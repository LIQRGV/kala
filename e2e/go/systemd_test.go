//go:build linux

package driver_test

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"testing"
	"time"

	"github.com/neo4j/neo4j-go-driver/v5/neo4j"
)

// Only the disposable systemd VM harness sets these per-run credentials.
func TestSystemdLifecycle(t *testing.T) {
	password := os.Getenv("KALA_SYSTEMD_TEST_ROOT")
	if password == "" {
		t.Skip("run e2e/systemd.sh on a disposable VM")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	defer cancel()
	driver := openDriver(t, ctx, "bolt://127.0.0.1:7687", neo4j.BasicAuth("root", password, ""))
	s := session(t, ctx, driver, "campaign")
	mustQuery(t, ctx, s, "CREATE (:CHARACTER {kala_handle:'committed', name:'Retained'}) AT TICK 9000")
	check := func() {
		t.Helper()
		rows := mustQuery(t, ctx, s, "MATCH (n {kala_handle:'committed'}) RETURN n.name")
		if len(rows) != 1 || rows[0].Values[0] != "Retained" {
			t.Fatal("lost committed fact")
		}
	}
	systemctl := func(args ...string) {
		t.Helper()
		if output, err := exec.CommandContext(ctx, "systemctl", args...).CombinedOutput(); err != nil {
			t.Fatalf("systemctl %v: %s (%v)", args, output, err)
		}
	}
	systemctl("restart", "kala.service")
	ready := func() {
		t.Helper()
		deadline := time.Now().Add(30 * time.Second)
		for {
			// Open a fresh session to require a working authenticated query.
			probe := driver.NewSession(ctx, neo4j.SessionConfig{DatabaseName: "campaign"})
			_, err := records(ctx, probe, "MATCH (n {kala_handle:'committed'}) RETURN n.name")
			probe.Close(ctx)
			if err == nil {
				return
			}
			if time.Now().After(deadline) {
				t.Fatal(err)
			}
			time.Sleep(200 * time.Millisecond)
		}
	}
	ready()
	check()
	tx, err := s.BeginTransaction(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if err := write(ctx, tx, "CREATE (:CHARACTER {kala_handle:'pending'}) AT TICK 9001", nil); err != nil {
		t.Fatal(err)
	}
	systemctl("kill", "--kill-whom=main", "--signal=SIGKILL", "kala.service")
	tx.Close(ctx)
	ready()
	check()
	if rows := mustQuery(t, ctx, s, "MATCH (n {kala_handle:'pending'}) RETURN n.name"); len(rows) != 0 {
		t.Fatal("uncommitted entity survived crash")
	}
}

func TestSystemdRemote(t *testing.T) {
	password := os.Getenv("KALA_SYSTEMD_TEST_READER")
	if password == "" {
		t.Skip("run e2e/systemd.sh on a disposable VM")
	}
	ctx := testContext(t)
	driver := openDriver(t, ctx, os.Getenv("KALA_SYSTEMD_TEST_URI"), neo4j.BasicAuth("narrator", password, ""))
	s := session(t, ctx, driver, "campaign")
	const read = "MATCH (n {kala_handle:'committed'}) RETURN n.name"
	rows := mustQuery(t, ctx, s, read)
	if len(rows) != 1 || rows[0].Values[0] != "Retained" {
		t.Fatal("missing campaign fact")
	}
	for _, denied := range []struct{ db, query string }{
		{"campaign", "CREATE (:CHARACTER {kala_handle:'denied'}) AT TICK 9100"}, {"other", read},
	} {
		_, err := records(ctx, session(t, ctx, driver, denied.db), denied.query)
		var boltErr *neo4j.Neo4jError
		if !errors.As(err, &boltErr) || boltErr.Code != "Neo.ClientError.Security.Forbidden" {
			t.Fatalf("expected denied access to %s, got %v", denied.db, err)
		}
	}
}
