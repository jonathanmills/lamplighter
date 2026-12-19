# Robinhood Policy definition for modeguard
#
# The mode bits to set and clear are in a modeguard_config block: write both
# set_mask and clear_mask (see example_modeguard.conf).

define_policy modeguard {
    status_manager = modeguard;
    scope { type == directory }
    default_action = modeguard.enforce_mode;
    default_lru_sort_attr = last_mod;
}
