package main

import (
	"bytes"
	"io"
	"log/slog"
	"strings"
	"testing"
	"time"
)

func gatewayLogger(t *testing.T, options gatewayOptions, output io.Writer) *slog.Logger {
	t.Helper()
	logger, err := options.logging.Logger(output)
	if err != nil {
		t.Fatal(err)
	}
	return logger
}

func TestGatewayLogFormatAndTimestamps(t *testing.T) {
	for _, tc := range []struct {
		args []string
		want string
	}{
		{nil, `{"ts":1234567890.25,`},
		{[]string{"--dev-mode"}, "ts=1234567890.25 "},
		{[]string{"--json-log"}, `{"ts":1234567890.25,`},
		{[]string{"--log-format=text"}, "ts=1234567890.25 "},
		{[]string{"--log-time-encoding=rfc3339"}, `{"ts":"2009-02-13T23:31:30Z",`},
	} {
		options, err := parseGatewayOptions(tc.args, io.Discard)
		if err != nil {
			t.Fatal(err)
		}
		var output bytes.Buffer
		logger := gatewayLogger(t, options, &output)
		if err := logger.Handler().Handle(t.Context(), slog.NewRecord(time.Unix(1234567890, 250000000).UTC(),
			slog.LevelInfo, testGatewayMessage, 0)); err != nil {
			t.Fatal(err)
		}
		if !strings.HasPrefix(output.String(), tc.want) {
			t.Fatalf("log line with %v = %q, want prefix %q", tc.args, output.String(), tc.want)
		}
	}
}
