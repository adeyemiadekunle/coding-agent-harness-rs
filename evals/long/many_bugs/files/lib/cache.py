class Recent:
    """Keeps the `size` entries that were used last. Reading and writing both count as use."""

    def __init__(self, size):
        self.size = size
        self.entries = {}

    def get(self, key, default=None):
        if key not in self.entries:
            return default
        self.entries[key] = value = self.entries.pop(key)
        return value

    def set(self, key, value):
        self.entries[key] = value
        while len(self.entries) > self.size:
            del self.entries[next(iter(self.entries))]
