package flagship

import (
	"os"
	"testing"
	"time"
)

// TestMain lowers the 5-second polling minimum so tests can poll every few
// milliseconds. Tests of the minimum itself restore it.
func TestMain(m *testing.M) {
	minPollInterval = time.Millisecond
	os.Exit(m.Run())
}
