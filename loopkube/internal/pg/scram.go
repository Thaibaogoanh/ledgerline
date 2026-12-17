package pg

// SCRAM-SHA-256 (RFC 5802, RFC 7677), the client half, as PostgreSQL and
// loopdb speak it: no channel binding ("n,,"), and an empty user name in
// the SCRAM messages because the server takes the user from the startup
// message.

import (
	"crypto/hmac"
	"crypto/pbkdf2"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"fmt"
	"strconv"
	"strings"
)

type scram struct {
	password    string
	clientNonce string
	clientBare  string
	authMessage string
	serverKey   []byte
}

func newScram(user, password string) (*scram, error) {
	raw := make([]byte, 18)
	if _, err := rand.Read(raw); err != nil {
		return nil, err
	}
	return newScramWithNonce(user, password, base64.StdEncoding.EncodeToString(raw)), nil
}

func newScramWithNonce(user, password, nonce string) *scram {
	return &scram{
		password:    password,
		clientNonce: nonce,
		clientBare:  "n=" + user + ",r=" + nonce,
	}
}

// clientFirst is "n,," (no channel binding, no authzid) + the bare message.
func (s *scram) clientFirst() string {
	return "n,," + s.clientBare
}

// clientFinal answers the server's first message with the proof.
func (s *scram) clientFinal(serverFirst string) (string, error) {
	attrs := parseAttrs(serverFirst)
	nonce, salt64, iterText := attrs["r"], attrs["s"], attrs["i"]
	if !strings.HasPrefix(nonce, s.clientNonce) || len(nonce) == len(s.clientNonce) {
		return "", errors.New("scram: server nonce does not extend ours")
	}
	salt, err := base64.StdEncoding.DecodeString(salt64)
	if err != nil || len(salt) == 0 {
		return "", errors.New("scram: bad salt")
	}
	iterations, err := strconv.Atoi(iterText)
	// A server asking for few iterations would make a stolen exchange cheap
	// to brute-force; RFC 7677 recommends at least 4096.
	if err != nil || iterations < 4096 || iterations > 10_000_000 {
		return "", fmt.Errorf("scram: refusing iteration count %q", iterText)
	}
	salted, err := pbkdf2.Key(sha256.New, s.password, salt, iterations, 32)
	if err != nil {
		return "", err
	}
	clientKey := mac(salted, "Client Key")
	storedKey := sha256.Sum256(clientKey)
	s.serverKey = mac(salted, "Server Key")
	withoutProof := "c=biws,r=" + nonce // biws = base64("n,,")
	s.authMessage = s.clientBare + "," + serverFirst + "," + withoutProof
	signature := mac(storedKey[:], s.authMessage)
	proof := make([]byte, len(clientKey))
	for i := range clientKey {
		proof[i] = clientKey[i] ^ signature[i]
	}
	return withoutProof + ",p=" + base64.StdEncoding.EncodeToString(proof), nil
}

// verify checks the server's signature: the server proves it knows the
// password too, so a fake server cannot just say "ok".
func (s *scram) verify(serverFinal string) error {
	attrs := parseAttrs(serverFinal)
	if e, ok := attrs["e"]; ok {
		return fmt.Errorf("scram: server error %q", e)
	}
	got, err := base64.StdEncoding.DecodeString(attrs["v"])
	if err != nil || s.serverKey == nil {
		return errors.New("scram: bad server signature")
	}
	if !hmac.Equal(got, mac(s.serverKey, s.authMessage)) {
		return errors.New("scram: the server's signature is wrong: not the real server")
	}
	return nil
}

func mac(key []byte, message string) []byte {
	h := hmac.New(sha256.New, key)
	h.Write([]byte(message))
	return h.Sum(nil)
}

func parseAttrs(message string) map[string]string {
	out := map[string]string{}
	for _, part := range strings.Split(message, ",") {
		if k, v, ok := strings.Cut(part, "="); ok && len(k) == 1 {
			if _, seen := out[k]; !seen {
				out[k] = v
			}
		}
	}
	return out
}
