"""cadkit: build, check and export parametric build123d models."""

from .body import Body
from .fncache import cached
from .params import Params, load_params

__version__ = "1.0.0"
APP_NAME = "Cadorphin"

__all__ = ["Body", "cached", "Params", "load_params", "__version__", "APP_NAME"]
