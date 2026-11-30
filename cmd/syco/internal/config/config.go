package config

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/BurntSushi/toml"
)

type Profile struct {
	Name    string
	Server  string
	Agent   string
	Minimal bool
}

type configFile struct {
	Default defaultSection            `toml:"default"`
	Profile map[string]profileSection `toml:"profile"`
}

type defaultSection struct {
	Profile string `toml:"profile"`
	Minimal bool   `toml:"minimal,omitempty"`
}

type profileSection struct {
	Server string `toml:"server,omitempty"`
	Agent  string `toml:"agent,omitempty"`
}

func resolveProfileName(cfg *configFile, profileFlag string) string {
	name := cfg.Default.Profile
	if envProfile := os.Getenv("SYCO_PROFILE"); envProfile != "" {
		name = envProfile
	}
	if profileFlag != "" {
		name = profileFlag
	}
	return name
}

func readConfig(configDir string) (*configFile, string, error) {
	cfgPath := filepath.Join(configDir, "config.toml")
	var cfg configFile
	if _, err := toml.DecodeFile(cfgPath, &cfg); err != nil {
		return nil, "", fmt.Errorf("reading config: %w", err)
	}
	return &cfg, cfgPath, nil
}

func LoadProfile(configDir, profileFlag string) (*Profile, error) {
	cfg, _, err := readConfig(configDir)
	if err != nil {
		return nil, err
	}

	name := resolveProfileName(cfg, profileFlag)
	if name == "" {
		return nil, fmt.Errorf("no active profile: set [default].profile in config.toml")
	}

	section, ok := cfg.Profile[name]
	if !ok {
		return nil, fmt.Errorf("profile %q not found in config.toml", name)
	}

	server := section.Server
	if envServer := os.Getenv("SYCO_SERVER"); envServer != "" {
		server = envServer
	}
	if server == "" {
		return nil, fmt.Errorf("server is required in profile %q or via SYCO_SERVER", name)
	}

	if _, _, err := net.SplitHostPort(server); err != nil {
		return nil, fmt.Errorf("invalid server %q: must be host:port", server)
	}

	agent := section.Agent
	if envAgent := os.Getenv("SYCO_AGENT"); envAgent != "" {
		agent = envAgent
	}

	return &Profile{
		Name:    name,
		Server:  server,
		Agent:   agent,
		Minimal: cfg.Default.Minimal,
	}, nil
}

func SetAgent(configDir, profileFlag, agent string) error {
	cfg, cfgPath, err := readConfig(configDir)
	if err != nil {
		return err
	}

	name := resolveProfileName(cfg, profileFlag)

	section, ok := cfg.Profile[name]
	if !ok {
		return fmt.Errorf("profile %q not found in config.toml", name)
	}

	section.Agent = agent
	cfg.Profile[name] = section

	return writeConfig(cfgPath, cfg)
}

func ListProfiles(configDir string) ([]string, error) {
	cfg, _, err := readConfig(configDir)
	if err != nil {
		return nil, err
	}

	names := make([]string, 0, len(cfg.Profile))
	for name := range cfg.Profile {
		names = append(names, name)
	}
	sort.Strings(names)
	return names, nil
}

func UseProfile(configDir, name string) error {
	cfg, cfgPath, err := readConfig(configDir)
	if err != nil {
		return err
	}

	if _, ok := cfg.Profile[name]; !ok {
		return fmt.Errorf("profile %q not found in config.toml", name)
	}

	cfg.Default.Profile = name
	return writeConfig(cfgPath, cfg)
}

func writeConfig(path string, cfg *configFile) error {
	f, err := os.Create(path)
	if err != nil {
		return err
	}
	defer f.Close()
	return toml.NewEncoder(f).Encode(cfg)
}

type credentialsFile map[string]credentialEntry

type credentialEntry struct {
	Token string `toml:"token"`
}

func SaveToken(configDir, profile, token string) error {
	return updateCredentials(configDir, func(creds credentialsFile) {
		creds[profile] = credentialEntry{Token: token}
	})
}

func updateCredentials(configDir string, change func(credentialsFile)) error {
	credPath := filepath.Join(configDir, "credentials.toml")
	creds := make(credentialsFile)
	data, err := os.ReadFile(credPath)
	switch {
	case err == nil:
		if _, err := toml.Decode(string(data), &creds); err != nil {
			return fmt.Errorf("reading credentials: %w", err)
		}
	case !errors.Is(err, os.ErrNotExist):
		return fmt.Errorf("reading credentials: %w", err)
	}
	change(creds)

	var buf bytes.Buffer
	if err := toml.NewEncoder(&buf).Encode(creds); err != nil {
		return err
	}
	return writeReplacing(configDir, "credentials.toml", buf.Bytes())
}

func writeReplacing(dir, name string, data []byte) error {
	tmp, err := os.CreateTemp(dir, name+".*")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	if _, err := tmp.Write(data); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmp.Name(), filepath.Join(dir, name))
}

func LoadToken(configDir, profile string) (string, error) {
	credPath := filepath.Join(configDir, "credentials.toml")
	creds := make(credentialsFile)
	if _, err := toml.DecodeFile(credPath, &creds); err != nil {
		return "", fmt.Errorf("reading credentials: %w", err)
	}

	entry, ok := creds[profile]
	if !ok || entry.Token == "" {
		return "", fmt.Errorf("no token for profile %q; run syco login", profile)
	}

	if err := checkTokenExpiry(entry.Token); err != nil {
		return "", err
	}

	return entry.Token, nil
}

func DeleteToken(configDir, profile string) error {
	return updateCredentials(configDir, func(creds credentialsFile) {
		delete(creds, profile)
	})
}

func decodeJWTPayload(token string) ([]byte, error) {
	parts := strings.Split(token, ".")
	if len(parts) < 2 {
		return nil, fmt.Errorf("invalid token")
	}
	payload := parts[1]
	switch len(payload) % 4 {
	case 2:
		payload += "=="
	case 3:
		payload += "="
	}
	return base64.URLEncoding.DecodeString(payload)
}

func checkTokenExpiry(token string) error {
	exp, err := TokenExpiry(token)
	if err != nil || !exp.After(time.Now()) {
		return fmt.Errorf("session expired, run syco login")
	}
	return nil
}

func TokenSubject(token string) (string, error) {
	decoded, err := decodeJWTPayload(token)
	if err != nil {
		return "", fmt.Errorf("invalid token payload")
	}
	var claims struct {
		Sub string `json:"sub"`
	}
	if err := json.Unmarshal(decoded, &claims); err != nil {
		return "", fmt.Errorf("invalid token claims")
	}
	return claims.Sub, nil
}

func TokenEmail(token string) string {
	decoded, err := decodeJWTPayload(token)
	if err != nil {
		return ""
	}
	var claims struct {
		Email string `json:"email"`
	}
	if err := json.Unmarshal(decoded, &claims); err != nil {
		return ""
	}
	return claims.Email
}

func TokenExpiry(token string) (time.Time, error) {
	decoded, err := decodeJWTPayload(token)
	if err != nil {
		return time.Time{}, fmt.Errorf("invalid token payload")
	}
	var claims struct {
		Exp int64 `json:"exp"`
	}
	if err := json.Unmarshal(decoded, &claims); err != nil {
		return time.Time{}, fmt.Errorf("invalid token claims")
	}
	return time.Unix(claims.Exp, 0), nil
}

func ConfigDir() string {
	if dir := os.Getenv("SYCO_CONFIG_DIR"); dir != "" {
		return dir
	}
	home, err := os.UserHomeDir()
	if err != nil {
		return filepath.Join(".", ".config", "syco")
	}
	return filepath.Join(home, ".config", "syco")
}
