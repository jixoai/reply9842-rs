// dcz2 cross-implementation conformance helper for the Rust repository.
//
// This program lives in the Rust repo and imports the Go production codec
// through a `replace` to a local checkout. It never writes into the Go
// repository. It is not part of the Go module.
//
// The corpus is NOT defined here: the Rust conformance test defines it once and
// can emit it as plain files (`--emit-corpus DIR`). This tool consumes that
// directory, so the two sides cannot drift.
//
// Modes:
//
//	generate  Encode every corpus case with the Go encoder and write
//	          <vectors>/go/<case>.<level>.dcz2. Run once when the corpus changes;
//	          the outputs are committed so `cargo test` can assert direction 1
//	          without a Go toolchain.
//
//	verify    Decode the checked-in Go payloads, re-encode them and check they
//	          are byte-identical to the committed bytes (proves the fixtures are
//	          genuine Go output, not hand-edited), then decode every Rust payload
//	          in <corpus>/rust/ (direction 2), and print byte-equality statistics
//	          between the two encoders (direction 4 evidence).
//
// Usage:
//
//	go run . -mode generate -vectors ../../crates/r9842-codec/tests/vectors -corpus /tmp/dcz2corpus
//	go run . -mode verify   -vectors ../../crates/r9842-codec/tests/vectors -corpus /tmp/dcz2corpus
//
// The corpus directory layout written by the Rust test is:
//
//	manifest.txt                 case|basefile|bodyfile|levels
//	base/<case>.bin              exact base bytes
//	body/<case>.bin              exact body bytes
//	rust/<case>.<n>.dcz2         Rust encoder output at level n
package main

import (
	"bytes"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"

	"github.com/jixoai/reply9842/internal/codec"
)

// manifestEntry is one row of <corpus>/manifest.txt.
type manifestEntry struct {
	Name   string
	Base   string // file path, relative to the corpus directory
	Body   string
	Levels []int
}

func main() {
	var (
		mode    = flag.String("mode", "verify", "generate|verify")
		vectors = flag.String("vectors", "", "tests/vectors directory (input/output of checked-in payloads)")
		corpus  = flag.String("corpus", "", "corpus directory written by the Rust test")
	)
	flag.Parse()

	if *vectors == "" || *corpus == "" {
		fmt.Fprintf(os.Stderr, "usage: %s -mode generate|verify -vectors DIR -corpus DIR\n", os.Args[0])
		os.Exit(2)
	}

	entries, err := readManifest(*corpus)
	if err != nil {
		fatal("read manifest: %v", err)
	}

	switch *mode {
	case "generate":
		if err := generate(*vectors, *corpus, entries); err != nil {
			fatal("generate: %v", err)
		}
	case "verify":
		if err := verify(*vectors, *corpus, entries); err != nil {
			fatal("verify: %v", err)
		}
	default:
		fatal("unknown -mode %q (want generate|verify)", *mode)
	}
}

// readManifest parses <corpus>/manifest.txt rows of "case|basefile|bodyfile|levels".
func readManifest(dir string) ([]manifestEntry, error) {
	data, err := os.ReadFile(filepath.Join(dir, "manifest.txt"))
	if err != nil {
		return nil, err
	}

	var out []manifestEntry
	for lineNo, line := range strings.Split(string(data), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		fields := strings.Split(line, "|")
		if len(fields) != 4 {
			return nil, fmt.Errorf("manifest line %d: want 4 fields, got %d", lineNo+1, len(fields))
		}
		var levels []int
		for _, part := range strings.Split(fields[3], ",") {
			part = strings.TrimSpace(part)
			if part == "" {
				continue
			}
			n, err := strconv.Atoi(part)
			if err != nil {
				return nil, fmt.Errorf("manifest line %d: bad level %q", lineNo+1, part)
			}
			levels = append(levels, n)
		}
		out = append(out, manifestEntry{
			Name:   fields[0],
			Base:   fields[1],
			Body:   fields[2],
			Levels: levels,
		})
	}
	if len(out) == 0 {
		return nil, errors.New("manifest is empty")
	}
	return out, nil
}

// load reads the base and body bytes for one entry.
func (e manifestEntry) load(dir string) (base, body []byte, err error) {
	base, err = os.ReadFile(filepath.Join(dir, e.Base))
	if err != nil {
		return nil, nil, fmt.Errorf("%s: read base %q: %w", e.Name, e.Base, err)
	}
	body, err = os.ReadFile(filepath.Join(dir, e.Body))
	if err != nil {
		return nil, nil, fmt.Errorf("%s: read body %q: %w", e.Name, e.Body, err)
	}
	return base, body, nil
}

// payloadPath is the committed fixture path for one case at one level.
func payloadPath(vectors, name string, level int) string {
	return filepath.Join(vectors, "go", fmt.Sprintf("%s.%d.dcz2", name, level))
}

// rustPayloadPath is the Rust encoder output path inside the corpus directory.
func rustPayloadPath(corpus, name string, level int) string {
	return filepath.Join(corpus, "rust", fmt.Sprintf("%s.%d.dcz2", name, level))
}

// generate encodes every corpus case with the Go encoder and writes the
// fixtures under <vectors>/go/.
//
// Empty-dictionary cases are not encodable; they are skipped here and asserted
// as rejections in verify().
func generate(vectors, corpus string, entries []manifestEntry) error {
	if err := os.MkdirAll(filepath.Join(vectors, "go"), 0o755); err != nil {
		return err
	}

	var total int
	for _, e := range entries {
		base, body, err := e.load(corpus)
		if err != nil {
			return err
		}
		if len(base) == 0 {
			fmt.Printf("skip  %-24s empty base: both encoders must reject\n", e.Name)
			continue
		}

		for _, level := range e.Levels {
			payload, err := codec.EncodeDcz2(body, level, base)
			if err != nil {
				return fmt.Errorf("%s level %d: EncodeDcz2: %w", e.Name, level, err)
			}
			if err := os.WriteFile(payloadPath(vectors, e.Name, level), payload, 0o644); err != nil {
				return err
			}
			total++
			fmt.Printf("write %-24s level %2d payload=%6d body=%6d\n", e.Name, level, len(payload), len(body))
		}
	}
	fmt.Printf("\nwrote %d fixtures under %s\n", total, filepath.Join(vectors, "go"))
	return nil
}

// verify performs the Go-side assertions.
func verify(vectors, corpus string, entries []manifestEntry) error {
	var (
		checked      int // checked-in fixtures verified
		determinismK int // re-encode matched committed bytes
		rustDecoded  int // Rust payloads Go could decode
		identical    int // Rust payload bytes == Go payload bytes
		compared     int // payload pairs actually compared
		divergent    []string
		emptyDictOK  int
	)

	for _, e := range entries {
		base, body, err := e.load(corpus)
		if err != nil {
			return err
		}
		if len(base) == 0 {
			// Shared contract: Go must reject an empty dictionary just as Rust
			// does. Asserted here because the Rust side can only check itself.
			if _, err := codec.EncodeDcz2(body, 9, base); err != nil {
				fmt.Printf("ok    %-24s empty base rejected by Go: %v\n", e.Name, err)
				emptyDictOK++
				continue
			}
			return fmt.Errorf("%s: Go encoder accepted an empty dictionary", e.Name)
		}

		for _, level := range e.Levels {
			committed, err := os.ReadFile(payloadPath(vectors, e.Name, level))
			if err != nil {
				return fmt.Errorf("%s level %d: read committed fixture: %w", e.Name, level, err)
			}

			// (a) the committed bytes decode with the Go reference decoder.
			got, err := codec.DecodeDcz2(committed, base)
			if err != nil {
				return fmt.Errorf("%s level %d: committed fixture does not decode: %w", e.Name, level, err)
			}
			if !bytes.Equal(got, body) {
				return fmt.Errorf("%s level %d: committed fixture decodes to %d bytes, want %d",
					e.Name, level, len(got), len(body))
			}
			checked++

			// (a2) pin the documented empty-body divergence from the Go side.
			// docs/wire-v3.md §7 requires v3 decoders to reject a frame with
			// Content_Checksum_flag=0, and klauspost/compress drops the checksum
			// for empty input. Asserting it here means a future Go release that
			// starts emitting the checksum fails this gate instead of silently
			// changing what the Rust fixtures mean.
			if e.Name == "empty_body" {
				frame := committed[codec.HeaderLen:]
				if len(frame) != 9 {
					return fmt.Errorf("empty_body level %d: Go empty-body frame is %d bytes, pinned at 9",
						level, len(frame))
				}
				const contentChecksumBit = 0b0000_0100
				if frame[4]&contentChecksumBit != 0 {
					return fmt.Errorf("empty_body level %d: Go empty-body descriptor is %#02x; "+
						"pinned as 0x20 (Content_Checksum_flag clear). The divergence this suite "+
						"documents has changed: re-measure and update README.md + conformance.rs",
						level, frame[4])
				}
			}
			// (b) re-encoding reproduces the committed bytes exactly, so the
			// fixtures are genuine encoder output and not hand-edited.
			reencoded, err := codec.EncodeDcz2(body, level, base)
			if err != nil {
				return fmt.Errorf("%s level %d: re-encode: %w", e.Name, level, err)
			}
			if !bytes.Equal(reencoded, committed) {
				return fmt.Errorf("%s level %d: Go encoder is not deterministic across processes "+
					"(committed fixture differs from a fresh encode: %d vs %d bytes)",
					e.Name, level, len(committed), len(reencoded))
			}
			determinismK++

			// (c) direction 2: Go decodes what Rust encoded.
			rustPayload, err := os.ReadFile(rustPayloadPath(corpus, e.Name, level))
			if err != nil {
				return fmt.Errorf("%s level %d: read Rust payload: %w", e.Name, level, err)
			}
			got, err = codec.DecodeDcz2(rustPayload, base)
			if err != nil {
				return fmt.Errorf("DIRECTION 2 FAILED: %s level %d: Go cannot decode Rust output: %w",
					e.Name, level, err)
			}
			if !bytes.Equal(got, body) {
				return fmt.Errorf("DIRECTION 2 FAILED: %s level %d: Go decoded Rust output to %d bytes, want %d",
					e.Name, level, len(got), len(body))
			}
			rustDecoded++

			// (d) direction 4 evidence: how often are the bytes identical?
			compared++
			if bytes.Equal(rustPayload, committed) {
				identical++
			} else {
				divergent = append(divergent, fmt.Sprintf("%s.%d (%dB vs %dB)",
					e.Name, level, len(rustPayload), len(committed)))
			}
		}
	}

	fmt.Printf("\nGo encoder decodes committed fixtures : %d/%d\n", checked, checked)
	fmt.Printf("Go encoder deterministic across runs : %d/%d\n", determinismK, determinismK)
	fmt.Printf("Go rejects empty dictionaries       : %d\n", emptyDictOK)
	fmt.Printf("Go decodes Rust payloads (direction 2) : %d/%d\n", rustDecoded, rustDecoded)
	fmt.Printf("byte-identical payload pairs          : %d/%d\n", identical, compared)
	if len(divergent) > 0 {
		sort.Strings(divergent)
		fmt.Printf("byte-divergent pairs (%d):\n", len(divergent))
		for _, d := range divergent {
			fmt.Printf("  %s\n", d)
		}
	}
	fmt.Println("\nall Go-side conformance checks passed")
	return nil
}

func fatal(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "conformance: "+format+"\n", args...)
	os.Exit(1)
}
