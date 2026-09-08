// FairPlay SAP helper for HomeCast (line protocol over stdin/stdout).
// Crypto from omarroth/doubletake internal/airplay (LGPL-3.0-or-later).
//
// Commands (one line each; hex is lowercase/uppercase OK):
//   NEW
//     -> OK <session-id>
//   M1 <session-id>
//     -> OK <m1-hex>
//   M3 <session-id> <m2-hex>
//     -> OK <m3-hex>
//   M4 <session-id> <m4-hex>
//     -> OK
//   WRAP <session-id> <raw-key-16-hex> <mask-16-hex>
//     -> OK <ekey-72-hex>
//   // Receiver (server) side — iPhone → HomeCast:
//   SM2 <session-id> <m1-hex>
//     -> OK <m2-hex>
//   SM4 <session-id> <m3-hex>
//     -> OK <m4-hex>
//   SUNWRAP <session-id> <ekey-72-hex>
//     -> OK <aes-key-16-hex>
//   FREE <session-id>
//     -> OK
//   QUIT
//     -> OK (exit)
//
// Errors: ERR <message>
package main

import (
	"bufio"
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"os"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
)

var (
	nextID   atomic.Uint64
	sessions sync.Map // id -> *fpsapSession
)

func main() {
	in := bufio.NewScanner(os.Stdin)
	// Large enough for hex m2/m3 lines.
	buf := make([]byte, 0, 256*1024)
	in.Buffer(buf, 1024*1024)

	out := bufio.NewWriter(os.Stdout)
	write := func(format string, args ...any) {
		fmt.Fprintf(out, format, args...)
		_ = out.Flush()
	}

	for in.Scan() {
		line := strings.TrimSpace(in.Text())
		if line == "" {
			continue
		}
		parts := strings.Fields(line)
		cmd := strings.ToUpper(parts[0])
		switch cmd {
		case "QUIT":
			write("OK\n")
			return
		case "NEW":
			s, err := newFPSAPSession(rand.Reader)
			if err != nil {
				write("ERR %s\n", err)
				continue
			}
			id := nextID.Add(1)
			sessions.Store(id, s)
			write("OK %d\n", id)
		case "M1":
			if len(parts) != 2 {
				write("ERR usage: M1 <id>\n")
				continue
			}
			s, ok := getSession(parts[1])
			if !ok {
				write("ERR unknown session\n")
				continue
			}
			m1 := s.message1()
			write("OK %s\n", hex.EncodeToString(m1))
		case "M3":
			if len(parts) != 3 {
				write("ERR usage: M3 <id> <m2-hex>\n")
				continue
			}
			s, ok := getSession(parts[1])
			if !ok {
				write("ERR unknown session\n")
				continue
			}
			m2, err := hex.DecodeString(parts[2])
			if err != nil {
				write("ERR bad m2 hex\n")
				continue
			}
			m3, err := s.exchangeM3(m2)
			if err != nil {
				write("ERR %s\n", err)
				continue
			}
			write("OK %s\n", hex.EncodeToString(m3))
		case "M4":
			if len(parts) != 3 {
				write("ERR usage: M4 <id> <m4-hex>\n")
				continue
			}
			s, ok := getSession(parts[1])
			if !ok {
				write("ERR unknown session\n")
				continue
			}
			m4, err := hex.DecodeString(parts[2])
			if err != nil {
				write("ERR bad m4 hex\n")
				continue
			}
			if err := s.confirmM4(m4); err != nil {
				write("ERR %s\n", err)
				continue
			}
			write("OK\n")
		case "WRAP":
			if len(parts) != 4 {
				write("ERR usage: WRAP <id> <key16-hex> <mask16-hex>\n")
				continue
			}
			s, ok := getSession(parts[1])
			if !ok {
				write("ERR unknown session\n")
				continue
			}
			keyB, err := hex.DecodeString(parts[2])
			if err != nil || len(keyB) != 16 {
				write("ERR key must be 16 bytes hex\n")
				continue
			}
			maskB, err := hex.DecodeString(parts[3])
			if err != nil || len(maskB) != 16 {
				write("ERR mask must be 16 bytes hex\n")
				continue
			}
			var raw [16]byte
			copy(raw[:], keyB)
			ekey, err := s.wrapKey(raw, bytes.NewReader(maskB))
			if err != nil {
				write("ERR %s\n", err)
				continue
			}
			write("OK %s\n", hex.EncodeToString(ekey[:]))
		case "SM2":
			// Server: m1 (client) → m2 (server)
			if len(parts) != 3 {
				write("ERR usage: SM2 <id> <m1-hex>\n")
				continue
			}
			s, ok := getSession(parts[1])
			if !ok {
				write("ERR unknown session\n")
				continue
			}
			m1, err := hex.DecodeString(parts[2])
			if err != nil {
				write("ERR bad m1 hex\n")
				continue
			}
			m2, err := s.processM1AsServer(m1)
			if err != nil {
				write("ERR %s\n", err)
				continue
			}
			write("OK %s\n", hex.EncodeToString(m2))
		case "SM4":
			// Server: m3 (client) → m4 (server)
			if len(parts) != 3 {
				write("ERR usage: SM4 <id> <m3-hex>\n")
				continue
			}
			s, ok := getSession(parts[1])
			if !ok {
				write("ERR unknown session\n")
				continue
			}
			m3, err := hex.DecodeString(parts[2])
			if err != nil {
				write("ERR bad m3 hex\n")
				continue
			}
			m4, err := s.processM3AsServer(m3)
			if err != nil {
				write("ERR %s\n", err)
				continue
			}
			write("OK %s\n", hex.EncodeToString(m4))
		case "SUNWRAP":
			// Server: unwrap 72-byte fpaeskey → 16-byte AES key
			if len(parts) != 3 {
				write("ERR usage: SUNWRAP <id> <ekey72-hex>\n")
				continue
			}
			s, ok := getSession(parts[1])
			if !ok {
				write("ERR unknown session\n")
				continue
			}
			ekey, err := hex.DecodeString(parts[2])
			if err != nil || len(ekey) != 72 {
				write("ERR ekey must be 72 bytes hex\n")
				continue
			}
			key, err := s.unwrapKey(ekey)
			if err != nil {
				write("ERR %s\n", err)
				continue
			}
			write("OK %s\n", hex.EncodeToString(key[:]))
		case "FREE":
			if len(parts) != 2 {
				write("ERR usage: FREE <id>\n")
				continue
			}
			id, err := strconv.ParseUint(parts[1], 10, 64)
			if err != nil {
				write("ERR bad id\n")
				continue
			}
			sessions.Delete(id)
			write("OK\n")
		default:
			write("ERR unknown command %s\n", cmd)
		}
	}
	if err := in.Err(); err != nil {
		fmt.Fprintf(os.Stderr, "stdin: %v\n", err)
		os.Exit(1)
	}
}

func getSession(idStr string) (*fpsapSession, bool) {
	id, err := strconv.ParseUint(idStr, 10, 64)
	if err != nil {
		return nil, false
	}
	v, ok := sessions.Load(id)
	if !ok {
		return nil, false
	}
	return v.(*fpsapSession), true
}
